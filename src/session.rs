use crate::{
    hosts::Hosts,
    platform::{self, Local},
    ssh,
    state::{self, Runtime, State},
    sys::{self, Child, Signals, Terminal},
    LOCAL,
};
use libc as c;
use std::{
    collections::VecDeque,
    io::{self, Read},
    os::fd::AsRawFd,
    path::Path,
};

fn probe(file: &str, host: &str) -> Result<(), String> {
    if host == LOCAL {
        return Ok(());
    }
    sys::probe(ssh(file, host, Some(("exit 0", false))))
}

pub fn switch(dir: &Path, destination: &str) -> Result<String, String> {
    change_target(dir, destination, &[])
}

fn change_target(dir: &Path, destination: &str, retained: &[Pane]) -> Result<String, String> {
    let _guard = state::update_lock(dir)?;
    let mut state = State::load(dir)?;
    let next = if destination == "-" {
        if state.previous.is_empty() {
            return Err("没有上一个目标".into());
        }
        state.previous
    } else {
        Hosts::target(destination)?
    };
    if next == state.current {
        return Ok(state.current);
    }
    Hosts::check_local(&state.file, &next)?;
    // 已经打开的交互终端可以直接恢复，不要求重新通过非交互认证。
    if !retained.iter().any(|p| p.host.as_ref() == Some(&next)) {
        probe(&state.file, &next)
            .map_err(|e| format!("switch failed: {}，仍使用 {} ({e})", next, state.current))?;
    }
    state.previous = state.current;
    state.current = next;
    state.save(dir)?;
    Ok(state.current)
}

struct Pane {
    child: Child,
    // A missing host denotes the local client, never a destination.
    host: Option<String>,
    pending: VecDeque<u8>,
    last: Vec<u8>,
    truncated: bool,
}
impl Pane {
    fn new(child: Child, host: Option<String>) -> Self {
        Self {
            child,
            host,
            pending: VecDeque::new(),
            last: Vec::new(),
            truncated: false,
        }
    }
    fn read(&mut self, visible: bool) -> Result<bool, String> {
        let Some(fd) = self.child.pty.as_mut() else {
            return Ok(false);
        };
        let mut buf = [0; 16384];
        let n = match fd.read(&mut buf) {
            Ok(0) => 0,
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(c::EIO) => 0,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(true),
            Err(e) => return Err(e.to_string()),
        };
        if n == 0 {
            self.child.pty.take();
            return Ok(false);
        }
        let data = &buf[..n];
        if visible {
            sys::send(1, data)?;
        } else {
            const LIMIT: usize = 128 * 1024;
            let overflow = (self.pending.len() + n).saturating_sub(LIMIT);
            if overflow > 0 {
                self.pending.drain(..overflow);
                self.truncated = true;
            }
            self.pending.extend(data);
        }
        let tail = if let Some(i) = data.iter().rposition(|&b| b == b'\n') {
            self.last.clear();
            &data[i + 1..]
        } else {
            data
        };
        if self.last.len() + tail.len() <= 512 {
            self.last.extend_from_slice(tail);
        } else {
            self.last.clear();
        }
        Ok(true)
    }
    fn drain(&mut self) -> Result<(), String> {
        // After waitpid, drain the final PTY output without waiting on grandchildren.
        for _ in 0..64 {
            let fd = self.child.fd();
            if fd < 0 || !sys::poll(&mut [sys::interest(fd)], 0)? || !self.read(true)? {
                break;
            }
        }
        Ok(())
    }
}

struct Session {
    panes: Vec<Pane>,
    tty: Terminal,
    runtime: Runtime,
    file: String,
    current: String,
    standalone: bool,
    login: bool,
    editing: bool,
    picker: Option<Hosts>,
    line: Vec<u8>,
    exit: Option<i32>,
}
impl Session {
    fn active(&self) -> Option<usize> {
        self.panes
            .iter()
            .position(|p| p.host.is_none())
            .or_else(|| {
                self.panes
                    .iter()
                    .position(|p| p.host.as_ref() == Some(&self.current))
            })
    }
    fn has_client(&self) -> bool {
        self.panes.iter().any(|p| p.host.is_none())
    }
    fn status(&self) -> String {
        let kind = if self.has_client() {
            "本地程序"
        } else if self.current == LOCAL {
            "本地终端"
        } else {
            "SSH"
        };
        format!("[pxsh {}] {}  · {kind}", self.runtime.id, self.current)
    }
    fn say(&self, text: &str) {
        let _ = sys::send(
            2,
            format!("{}\r\n", text.trim_end_matches('\n').replace('\n', "\r\n")).as_bytes(),
        );
    }
    fn redraw(&mut self) -> Result<(), String> {
        let Some(i) = self.active() else {
            return Ok(());
        };
        let p = &mut self.panes[i];
        if !p.pending.is_empty() {
            if p.truncated {
                sys::send(
                    2,
                    "[pxsh] 后台输出已截断，仅显示最后 128 KiB\r\n".as_bytes(),
                )?;
            }
            let (a, b) = p.pending.as_slices();
            sys::send(1, a)?;
            sys::send(1, b)?;
            p.pending.clear();
            p.truncated = false;
        } else if p.host.is_some() && !p.last.contains(&27) {
            sys::send(1, &p.last)?;
        }
        p.child.signal(c::SIGWINCH);
        Ok(())
    }
    fn ensure_shell(&mut self, host: &str) -> Result<(), String> {
        if self.panes.iter().any(|p| p.host.as_deref() == Some(host)) {
            return Ok(());
        }
        let cmd = if host == LOCAL {
            platform::native_bash(None, self.login)?
        } else {
            ssh(&self.file, host, None)
        };
        let child = Child::spawn(Some(&self.tty), || Ok(cmd))?;
        self.panes.push(Pane::new(child, Some(host.to_owned())));
        Ok(())
    }
    fn start_local(&mut self, local: Local<'_>, path_only: bool) -> Result<(), String> {
        if self.has_client() {
            return Err("当前已有本地程序，先退出该程序".into());
        }
        if matches!(local, Local::Program([])) {
            return Err("用法 local [--path] PROGRAM [args...]".into());
        }
        probe(&self.file, &self.current)
            .map_err(|e| format!("目标不可用 {} ({e})", self.current))?;
        if path_only {
            let _ = sys::send(
                2,
                "pxsh: PATH 模式只转发通过 PATH 或 SHELL 调用的 Bash。\n".as_bytes(),
            );
        }
        let child = Child::spawn(Some(&self.tty), || {
            platform::configure_local(&self.runtime, path_only, local)
        })?;
        self.panes.push(Pane::new(child, None));
        Ok(())
    }
    fn sync(&mut self, notify: bool) -> Result<(), String> {
        let next = State::load(&self.runtime.dir)?.current;
        if next == self.current {
            return Ok(());
        }
        if !self.has_client() {
            self.ensure_shell(&next)?;
        }
        self.current = next;
        if notify && self.tty.enabled() {
            self.say(&format!("\n{}", self.status()));
            if !self.editing {
                self.redraw()?;
            }
        }
        Ok(())
    }
    fn reap(&mut self) -> Result<(), String> {
        let mut i = 0;
        while i < self.panes.len() {
            let Some(code) = self.panes[i].child.status()? else {
                i += 1;
                continue;
            };
            let active = self.active() == Some(i);
            let mut pane = self.panes.swap_remove(i);
            if active {
                pane.drain()?;
                if self.standalone || pane.host.is_some() {
                    self.exit = Some(code);
                    return Ok(());
                }
                self.ensure_shell(&self.current.clone())?;
                self.say(&format!("\n{}", self.status()));
                self.redraw()?;
            }
        }
        Ok(())
    }
    fn prompt(&self) -> Result<(), String> {
        sys::send(
            2,
            if self.picker.is_some() {
                "选择目标 (序号或名称)> ".as_bytes()
            } else {
                b"pxsh> "
            },
        )
    }
    fn control(&mut self) -> Result<(), String> {
        let picker = self.picker.take();
        let s = std::str::from_utf8(&self.line).map_err(|_| "控制命令需要 UTF-8")?;
        let mut args = split(s)?;
        if let Some(hosts) = picker {
            if args.len() > 1 {
                return Err("只接受一个目标".into());
            }
            if let Some(selection) = args.first() {
                let host = crate::select(&hosts, selection)?;
                args = vec!["switch".into(), host];
            }
        }
        let Some((cmd, rest)) = args.split_first() else {
            return self.redraw();
        };
        match cmd.as_str() {
            "back" => {}
            "quit" | "exit" => {
                self.exit = Some(0);
                return Ok(());
            }
            "status" => self.say(&self.status()),
            "list" => self.say(&crate::inventory(&Hosts::read(&self.file)?, false)),
            "switch" | "enter" => match rest {
                [] => {
                    let hosts = Hosts::read(&self.file)?;
                    self.say(&crate::inventory(&hosts, true));
                    self.picker = Some(hosts);
                    self.editing = true;
                    return self.prompt();
                }
                [host] => {
                    let retained = if self.has_client() {
                        &[][..]
                    } else {
                        &self.panes[..]
                    };
                    change_target(&self.runtime.dir, host, retained)?;
                    self.sync(false)?;
                    self.say(&self.status());
                }
                _ => return Err("用法 switch [HOST|-]".into()),
            },
            "local" | "run" => {
                let path = rest.first().is_some_and(|s| s == "--path");
                let mut argv = &rest[usize::from(path)..];
                if argv.first().is_some_and(|s| s == "--") {
                    argv = &argv[1..];
                }
                return self.start_local(Local::Program(argv), path);
            }
            "send" if rest == ["ctrl-]"] => self.forward(&[29])?,
            _ => self
                .say("switch [HOST|-] · list · status · local PROGRAM · back · exit · send ctrl-]"),
        }
        self.redraw()
    }
    fn forward(&self, bytes: &[u8]) -> Result<(), String> {
        if let Some(i) = self.active() {
            let fd = self.panes[i].child.fd();
            if fd >= 0 {
                sys::send(fd, bytes)?;
            }
        }
        Ok(())
    }
    fn keyboard(&mut self) -> Result<(), String> {
        let mut buf = [0; 4096];
        let n = sys::keyboard(&mut buf)?;
        if n == 0 {
            self.exit = Some(0);
        }
        let mut chunk = &buf[..n];
        while !chunk.is_empty() && self.exit.is_none() {
            if !self.editing {
                let end = chunk.iter().position(|&c| c == 29).unwrap_or(chunk.len());
                self.forward(&chunk[..end])?;
                if end == chunk.len() {
                    break;
                }
                chunk = &chunk[end + 1..];
                self.editing = true;
                self.say(&format!(
                    "\n{}\n[ switch · list · status · local PROGRAM · exit · 回车返回 ]",
                    self.status()
                ));
                self.prompt()?;
                continue;
            }
            let b = chunk[0];
            chunk = &chunk[1..];
            match b {
                b'\r' | b'\n' => {
                    if b == b'\r' && chunk.starts_with(b"\n") {
                        chunk = &chunk[1..];
                    }
                    self.editing = false;
                    self.say("");
                    if let Err(e) = self.control() {
                        self.say(&format!("pxsh: {e}"));
                        self.redraw()?;
                    }
                    self.line.clear();
                }
                3 | 27 | 29 => {
                    self.line.clear();
                    self.editing = false;
                    self.picker = None;
                    self.say("");
                    self.redraw()?;
                }
                8 | 127 | 21 => {
                    if b == 21 {
                        self.line.clear();
                    } else {
                        while let Some(x) = self.line.pop() {
                            if x & 0xc0 != 0x80 {
                                break;
                            }
                        }
                    }
                    sys::send(2, b"\r\x1b[K")?;
                    self.prompt()?;
                    sys::send(2, &self.line)?;
                }
                32.. if self.line.len() < 4096 => {
                    self.line.push(b);
                    sys::send(2, &[b])?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn events(
        &mut self,
        signals: &mut Signals,
        mut changes: Option<std::fs::File>,
    ) -> Result<i32, String> {
        let mut fds = Vec::new();
        while self.exit.is_none() {
            fds.clear();
            fds.push(sys::interest(if self.tty.enabled() { 0 } else { -1 }));
            fds.push(sys::interest(signals.file.as_raw_fd()));
            fds.push(sys::interest(
                changes.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            ));
            fds.extend(self.panes.iter().map(|p| sys::interest(p.child.fd())));
            // Only fall back to a periodic refresh when a watch cannot be created.
            let timeout = if !self.tty.enabled() || changes.is_some() {
                -1
            } else {
                250
            };
            let ready = sys::poll(&mut fds, timeout)?;
            if fds[1].revents != 0 {
                while let Some(sig) = signals.next()? {
                    match sig {
                        c::SIGCHLD => {}
                        c::SIGWINCH => {
                            self.tty.resize();
                            for p in &self.panes {
                                if p.child.fd() >= 0 {
                                    self.tty.resize_child(p.child.fd());
                                }
                            }
                        }
                        _ => return Ok(128 + sig),
                    }
                }
            }
            let mut refresh = !ready || fds[2].revents != 0;
            if fds[2].revents != 0 {
                if let Some(file) = changes.as_mut() {
                    let mut buf = [0; 4096];
                    match file.read(&mut buf) {
                        Ok(n) if n > 0 => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        _ => changes = None,
                    }
                }
            }
            // State is replaced atomically. Check before forwarding typed input
            // even if the corresponding inotify event arrived after poll.
            refresh |= fds[0].revents != 0;
            if refresh {
                self.sync(true)?;
            }
            let active = self.active();
            for (i, fd) in fds[3..].iter().enumerate() {
                if fd.revents != 0 {
                    self.panes[i].read(!self.editing && active == Some(i))?;
                }
            }
            if fds[0].revents != 0 {
                self.keyboard()?;
            }
            // A synchronous probe can consume SIGCHLD for another pane.
            if fds[1].revents != 0
                || fds[0].revents != 0
                || fds[3..].iter().any(|p| p.revents & c::POLLHUP != 0)
            {
                self.reap()?;
            }
        }
        Ok(self.exit.unwrap_or(0))
    }
}

pub enum Mode<'a> {
    Enter,
    Login,
    Client(Local<'a>, bool),
}

pub fn run(file: String, current: String, mode: Mode<'_>) -> Result<i32, String> {
    Hosts::check_local(&file, &current)?;
    let mut signals = Signals::new()?;
    let runtime = Runtime::new()?;
    State {
        file: file.clone(),
        current: current.clone(),
        previous: String::new(),
    }
    .save(&runtime.dir)?;
    let tty = Terminal::new()?;
    let standalone = matches!(mode, Mode::Client(..));
    if !tty.enabled() && !standalone {
        return Err("enter 需要真实终端，非交互执行请用 pxsh exec".into());
    }
    // A non-interactive launcher has no terminal to switch. Its Bash shims
    // read the current target directly on each call, so no watch is needed.
    let changes = if tty.enabled() {
        sys::watch(&runtime.dir)
    } else {
        None
    };
    let mut session = Session {
        panes: Vec::new(),
        tty,
        runtime,
        file,
        current: current.clone(),
        standalone,
        login: matches!(mode, Mode::Login),
        editing: false,
        picker: None,
        line: Vec::new(),
        exit: None,
    };
    match mode {
        Mode::Client(local, path_only) => session.start_local(local, path_only)?,
        Mode::Enter | Mode::Login => session.ensure_shell(&current)?,
    }
    if session.tty.enabled() {
        session.say(&format!("{}  ·  Ctrl+] 打开控制栏", session.status()));
        session.sync(true)?;
    }
    session.events(&mut signals, changes)
}

// Parse the local control bar only. Shell commands are never expanded here.
fn split(line: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = None;
    let mut have = false;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if quoted != Some('\'') => word.push(chars.next().ok_or("转义不完整")?),
            _ if quoted == Some(ch) => quoted = None,
            _ if quoted.is_some() => word.push(ch),
            '\'' | '"' => quoted = Some(ch),
            ' ' | '\t' => {
                if have {
                    out.push(std::mem::take(&mut word));
                    have = false;
                }
                continue;
            }
            _ => word.push(ch),
        }
        have = true;
    }
    if quoted.is_some() {
        return Err("引号未闭合".into());
    }
    if have {
        out.push(word);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn controls() {
        assert_eq!(
            super::split(r#"local "two words" '' $HOME a\ b"#).unwrap(),
            ["local", "two words", "", "$HOME", "a b"]
        );
        assert!(super::split("local '").is_err());
    }
}
