//! Match literal management commands only at the start of a fresh input line.
//! Never interpret remote output as commands.
use crate::sys;

const COMMANDS: &[&[u8]] = &[
    b"pxsh switch",
    b"pxsh forget",
    b"pxsh status",
    b"pxsh list",
    b"pxsh scope",
    b"pxsh local",
    b"pxsh help",
    b"pxsh exit",
];

#[derive(Default)]
pub struct Input {
    prefix: Vec<u8>,
    literal: bool,
    paste: bool,
    alternate: bool,
    keys: Escape,
    screen: Escape,
}

// Keep incomplete terminal markers across PTY reads.
#[derive(Default)]
struct Escape(Vec<u8>);

impl Escape {
    fn feed(&mut self, bytes: &[u8], markers: &[(&[u8], bool)], mode: &mut bool) {
        if self.0.is_empty() && !bytes.contains(&27) {
            return;
        }
        for &b in bytes {
            if b == 27 {
                self.0.clear();
            } else if self.0.is_empty() {
                continue;
            }
            self.0.push(b);
            if let Some((marker, value)) = markers.iter().find(|(m, _)| m.starts_with(&self.0)) {
                if marker.len() == self.0.len() {
                    *mode = *value;
                    self.0.clear();
                }
            } else {
                self.0.clear();
            }
        }
    }
}

impl Input {
    pub fn output(&mut self, data: &[u8]) {
        let before = self.alternate;
        self.screen.feed(
            data,
            &[
                (b"\x1b[?1049h", true),
                (b"\x1b[?1049l", false),
                (b"\x1b[?1047h", true),
                (b"\x1b[?1047l", false),
                (b"\x1b[?47h", true),
                (b"\x1b[?47l", false),
            ],
            &mut self.alternate,
        );
        if before && !self.alternate {
            self.literal = false;
        }
    }

    // Return the number of consumed bytes and the command verb. Until the
    // boundary matches, preserve every original byte for the foreground PTY.
    pub fn route(&mut self, fd: i32, data: &[u8]) -> Result<Option<(usize, Vec<u8>)>, String> {
        let pasted = self.paste;
        self.keys.feed(
            data,
            &[(b"\x1b[200~", true), (b"\x1b[201~", false)],
            &mut self.paste,
        );
        let old = self.prefix.len();
        let shown = if old >= 5 { old } else { 0 };
        if !self.literal && !self.alternate && !self.paste && !pasted && !data.contains(&27) {
            for (i, &b) in data.iter().enumerate() {
                if matches!(b, b' ' | b'\r' | b'\n') && COMMANDS.contains(&self.prefix.as_slice()) {
                    sys::send(2, &self.prefix[shown..])?;
                    let verb = self.prefix[5..].to_vec();
                    self.prefix.clear();
                    return Ok(Some((i, verb)));
                }
                self.prefix.push(b);
                if !COMMANDS.iter().any(|cmd| cmd.starts_with(&self.prefix)) {
                    break;
                }
                if i + 1 == data.len() {
                    if self.prefix.len() >= 5 {
                        sys::send(2, &self.prefix[shown..])?;
                    }
                    return Ok(None);
                }
            }
        }
        if shown > 0 {
            sys::send(2, format!("\x1b[{shown}D\x1b[K").as_bytes())?;
        }
        if old > 0 {
            sys::send(fd, &self.prefix[..old])?;
        }
        self.prefix.clear();
        sys::send(fd, data)?;
        self.literal = !matches!(data.last(), Some(b'\r' | b'\n' | 3 | 21));
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        os::{fd::AsRawFd, unix::net::UnixStream},
    };

    #[test]
    fn markers_may_straddle_reads() {
        let mut input = Input::default();
        input.output(b"prompt\x1b[?10");
        input.output(b"49h");
        assert!(input.alternate);
        input.output(b"\x1b[?");
        input.output(b"1049l");
        assert!(!input.alternate);
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        let mut expected = Vec::new();
        for fragment in [
            b"\x1b[2".as_slice(),
            b"00~\r",
            b"pxsh exit\r",
            b"\x1b[201~\r",
            b"p",
            b"x",
            b"shx status\r",
        ] {
            assert!(input.route(sender.as_raw_fd(), fragment).unwrap().is_none());
            expected.extend_from_slice(fragment);
        }
        drop(sender);
        let mut received = Vec::new();
        receiver.read_to_end(&mut received).unwrap();
        assert_eq!(received, expected);
        assert!(!input.paste);
    }
}
