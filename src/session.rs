use crate::{
    adapter::Adapter,
    hosts::Hosts,
    input::Input,
    platform::{self, Local},
    ssh,
    state::{self, Route, Runtime, ScopeKey, State},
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
    sys::probe(ssh(file, host, Some(("exit 0", false)))?)
}

fn launch(
    runtime: &Runtime,
    file: &str,
    host: &str,
    local: Local<'_>,
    path_only: bool,
    tty: Option<&Terminal>,
) -> Result<Child, String> {
    probe(file, host).map_err(|e| format!("unavailable target {host} ({e})"))?;
    if path_only {
        let _ = sys::send(
            2,
            "pxsh: --path only forwards Bash via PATH or SHELL. Absolute paths run locally.\n"
                .as_bytes(),
        );
    }
    // Only --follow explicitly omits the terminal. Become a subreaper after
    // the SSH probe so its connection helpers cannot prolong the session.
    if tty.is_none() {
        sys::subreaper()?;
    }
    Child::spawn(tty, || platform::configure_local(runtime, path_only, local))
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Current,
    Number(usize),
    Value(&'a str),
}

pub fn switch(args: &[String]) -> Result<String, String> {
    let (target, host) = match args {
        [host] => (Target::Current, host),
        [id, host] if id.starts_with('@') => (Target::Number(scope_id(id)?), host),
        [flag, value, host] if flag == "--id" => (Target::Value(value), host),
        _ => return Err("usage: pxsh switch [@N | --id VALUE] HOST".into()),
    };
    let session = state::select()?;
    let (id, route) = change_target(&session.dir, session.current, target, host, &[])?;
    if matches!(target, Target::Current) && id == 0 {
        Ok(route.current)
    } else {
        Ok(format!("@{id}  {}  {}", route.value, route.current))
    }
}

fn forget(dir: &Path, current: bool, args: &[String]) -> Result<String, String> {
    let key = match args {
        [id] if id.starts_with('@') => ScopeKey::Number(scope_id(id)?),
        [flag, value] if flag == "--id" => ScopeKey::Value(value),
        _ => return Err("usage: pxsh forget @N | --id VALUE".into()),
    };
    Ok(match State::forget(dir, current, key)? {
        Some(id) => format!("forgot @{id}"),
        None => "scope not found".into(),
    })
}

pub fn forget_selected(args: &[String]) -> Result<String, String> {
    let session = state::select()?;
    forget(&session.dir, session.current, args)
}

fn change_target(
    dir: &Path,
    current: bool,
    target: Target<'_>,
    destination: &str,
    retained: &[Pane],
) -> Result<(usize, Route), String> {
    let _guard = state::update_lock(dir)?;
    let mut state = State::load(dir)?;
    let before = state.routes.len();
    if !current && !state.service {
        return Err("the background service has stopped".into());
    }
    let index = match target {
        Target::Current => match state.value()? {
            Some(value) => state.register(&value)?,
            None if current => 0,
            None => {
                return Err(
                    "specify @N or --id VALUE to select a conversation, @0 is the default".into(),
                )
            }
        },
        Target::Number(id) => state.index(id)?,
        Target::Value(_) if state.scope.is_empty() => {
            return Err("scope is disabled for this session".into())
        }
        Target::Value(value) => state.register(value)?,
    };
    let route = &mut state.routes[index];
    let next = if destination == "-" {
        if route.previous.is_empty() {
            return Err("no previous target".into());
        }
        std::mem::take(&mut route.previous)
    } else {
        Hosts::target(destination)?
    };
    if next != route.current {
        Hosts::check_local(&state.file, &next)?;
        // 已经打开的交互终端可以直接恢复，不要求重新通过非交互认证。
        if index != 0 || !retained.iter().any(|p| p.host.as_ref() == Some(&next)) {
            probe(&state.file, &next)
                .map_err(|e| format!("switch failed: {}, keeping {} ({e})", next, route.current))?;
        }
        route.previous = std::mem::replace(&mut route.current, next);
        state.save(dir)?;
    } else if index == before {
        state.save(dir)?;
    }
    let route = state.routes.swap_remove(index);
    Ok((route.number, route))
}

enum Picker {
    Scope,
    Host(usize, Hosts),
    Launch(Vec<String>, bool),
}

fn scope_id(s: &str) -> Result<usize, String> {
    let s = s.strip_prefix('@').unwrap_or(s);
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid scope number".into());
    }
    s.parse().map_err(|_| "invalid scope number".into())
}

struct Pane {
    child: Child,
    // A missing host denotes the local client, never a destination.
    host: Option<String>,
    input: Input,
    pending: VecDeque<u8>,
    last: Vec<u8>,
    truncated: bool,
}
impl Pane {
    fn new(child: Child, host: Option<String>) -> Self {
        Self {
            child,
            host,
            input: Input::default(),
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
        self.input.output(data);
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
    scoped: bool,
    standalone: bool,
    login: bool,
    editing: bool,
    picker: Option<Picker>,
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
            "local program"
        } else if self.current == LOCAL {
            "local terminal"
        } else {
            "SSH"
        };
        let role = if self.scoped { "  · default @0" } else { "" };
        format!("[pxsh] {}  · {kind}{role}", self.current)
    }
    fn show_route(&self, id: usize, route: &Route) {
        self.say(&format!("@{id}  {}  {}", route.value, route.current));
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
                    "[pxsh] background output truncated to the last 128 KiB\r\n".as_bytes(),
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
            // The local pane can manage this session without forwarding Bash.
            let mut shell = platform::native_bash(None, self.login)?;
            shell.env("PXSH_CONTROL_DIR", &self.runtime.dir);
            shell
        } else {
            ssh(&self.file, host, None)?
        };
        let child = Child::spawn(Some(&self.tty), || Ok(cmd))?;
        self.panes.push(Pane::new(child, Some(host.to_owned())));
        Ok(())
    }
    fn start_local(&mut self, local: Local<'_>, path_only: bool) -> Result<(), String> {
        if self.has_client() {
            return Err("exit the active local program first".into());
        }
        if matches!(local, Local::Program([])) {
            return Err("usage: pxsh local [--path] PROGRAM [ARGS...]".into());
        }
        let child = launch(
            &self.runtime,
            &self.file,
            &self.current,
            local,
            path_only,
            Some(&self.tty),
        )?;
        self.panes.push(Pane::new(child, None));
        Ok(())
    }
    fn sync(&mut self, notify: bool) -> Result<(), String> {
        let mut state = State::load(&self.runtime.dir)?;
        self.scoped = !state.scope.is_empty();
        if state.routes[0].current == self.current {
            return Ok(());
        }
        let next = state.routes.swap_remove(0).current;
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
        let text = match self.picker {
            Some(Picker::Scope) => "Select scope (number or @N)> ",
            Some(Picker::Host(..)) => "Select target (number or name)> ",
            Some(Picker::Launch(..)) => "Start locally? [y/N] ",
            None => "pxsh ",
        };
        sys::send(2, text.as_bytes())
    }
    fn pick(&mut self, picker: Picker) -> Result<(), String> {
        self.picker = Some(picker);
        self.editing = true;
        self.prompt()
    }
    fn pick_host(&mut self, id: usize) -> Result<(), String> {
        if id > 0 {
            State::load(&self.runtime.dir)?.index(id)?;
        }
        let hosts = Hosts::read(&self.file)?;
        self.say(&crate::inventory(&hosts, true));
        self.pick(Picker::Host(id, hosts))
    }
    fn change(&mut self, id: usize, host: &str) -> Result<(), String> {
        let retained = if self.has_client() {
            &[][..]
        } else {
            &self.panes[..]
        };
        let (_, route) =
            change_target(&self.runtime.dir, true, Target::Number(id), host, retained)?;
        if id == 0 {
            self.sync(false)?;
            self.say(&self.status());
        } else {
            self.show_route(id, &route);
        }
        self.redraw()
    }
    fn control(&mut self) -> Result<(), String> {
        let picker = self.picker.take();
        let s = std::str::from_utf8(&self.line).map_err(|_| "control commands must be UTF-8")?;
        if self.line.len() > 4096 {
            return Err("command too long".into());
        }
        let args = split(s)?;
        let Some((cmd, rest)) = args.split_first() else {
            return self.redraw();
        };
        if let Some(picker) = picker {
            if !rest.is_empty() {
                return Err("choose one item".into());
            }
            return match picker {
                Picker::Launch(argv, path) if s.eq_ignore_ascii_case("y") => {
                    self.start_local(Local::Program(&argv), path)
                }
                Picker::Launch(..) => self.redraw(),
                Picker::Scope => self.pick_host(scope_id(cmd)?),
                Picker::Host(id, hosts) => self.change(id, &crate::select(&hosts, cmd)?),
            };
        }
        match cmd.as_str() {
            "exit" if rest.is_empty() => {
                self.exit = Some(0);
                return Ok(());
            }
            "status" | "scope" => {
                let state = match rest {
                    [] => State::load(&self.runtime.dir)?,
                    [name] if cmd == "scope" => State::set_scope(&self.runtime.dir, name)?,
                    _ => return Err("usage: pxsh scope [NAME|off] or pxsh status".into()),
                };
                self.scoped = !state.scope.is_empty();
                if cmd == "status" {
                    self.say(&self.status());
                }
                if self.scoped || cmd != "status" {
                    // Keyboard controls act on the terminal default, not a child process's ID.
                    self.say(&state.describe((cmd == "status").then_some(0)));
                }
            }
            "list" if rest.is_empty() => self.say(&crate::inventory(&Hosts::read(&self.file)?, false)),
            "forget" => self.say(&forget(&self.runtime.dir, true, rest)?),
            "switch" => match rest {
                [] => {
                    let state = State::load(&self.runtime.dir)?;
                    if state.routes.len() > 1 {
                        self.say(&state.describe(None));
                        return self.pick(Picker::Scope);
                    }
                    return self.pick_host(0);
                }
                [id] if id.starts_with('@') => return self.pick_host(scope_id(id)?),
                [host] => return self.change(0, host),
                [id, host] if id.starts_with('@') => return self.change(scope_id(id)?, host),
                [flag, value, host] if flag == "--id" => {
                    let (id, route) = change_target(&self.runtime.dir, true, Target::Value(value), host, &[])?;
                    self.show_route(id, &route);
                }
                _ => return Err("usage: pxsh switch [@N | --id VALUE] [HOST|-]".into()),
            },
            "local" => {
                let path = rest.first().is_some_and(|s| s == "--path");
                let argv = &rest[usize::from(path)..];
                if argv.first().is_none_or(|p| p.is_empty() || p.starts_with('-')) {
                    return Err("usage: pxsh local [--path] PROGRAM [ARGS...]".into());
                }
                if self.has_client() {
                    return Err("exit the active local program first".into());
                }
                return self.pick(Picker::Launch(argv.to_vec(), path));
            }
            "help" if rest.is_empty() => self.say(
                "pxsh switch [@N | --id VALUE] [HOST|-] · pxsh forget @N | --id VALUE · pxsh scope [NAME|off]\npxsh status · pxsh list · pxsh local [--path] PROGRAM · pxsh exit",
            ),
            _ => return Err("unknown command or arguments, type pxsh help".into()),
        }
        self.redraw()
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
                let Some(i) = self.active() else { break };
                let pane = &mut self.panes[i];
                let fd = pane.child.fd();
                if fd < 0 {
                    break;
                }
                // One read may include the end of an ordinary command followed
                // by a fresh management line. Never depend on PTY packet sizes.
                let n = chunk
                    .iter()
                    .position(|b| matches!(b, b'\r' | b'\n'))
                    .map_or(chunk.len(), |i| i + 1);
                let Some((used, verb)) = pane.input.route(fd, &chunk[..n])? else {
                    chunk = &chunk[n..];
                    continue;
                };
                self.editing = true;
                self.line = verb;
                chunk = &chunk[used..];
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
                    // Do not accept the tail of a command as launch confirmation.
                    if matches!(self.picker, Some(Picker::Launch(..))) {
                        break;
                    }
                }
                3 | 27 => {
                    self.line.clear();
                    self.editing = false;
                    self.picker = None;
                    self.say("");
                    self.redraw()?;
                }
                // Keep one overflow byte so Enter rejects the entire line.
                _ if self.line.len() > 4096 => {}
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
                32.. => {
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
        mut adapter: Adapter,
    ) -> Result<i32, String> {
        let mut fds = Vec::new();
        while self.exit.is_none() {
            fds.clear();
            fds.push(sys::interest(if self.tty.enabled() { 0 } else { -1 }));
            fds.push(sys::interest(signals.file.as_raw_fd()));
            fds.push(sys::interest(
                changes.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            ));
            fds.push(sys::interest(adapter.fd()));
            fds.extend(self.panes.iter().map(|p| sys::interest(p.child.fd())));
            // Only fall back to a periodic refresh when a watch cannot be created.
            let timeout = if !self.tty.enabled() || changes.is_some() {
                -1
            } else {
                250
            };
            let ready = sys::poll(&mut fds, adapter.timeout(timeout))?;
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
            adapter.update(&self.runtime.dir, fds[3].revents != 0);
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
            for (i, fd) in fds[4..].iter().enumerate() {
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
                || fds[4..].iter().any(|p| p.revents & c::POLLHUP != 0)
            {
                self.reap()?;
                adapter.reap();
            }
        }
        Ok(self.exit.unwrap_or(0))
    }
}

pub enum Mode<'a> {
    Enter,
    Login,
    Client(Local<'a>, bool),
    Follow(&'a [String], bool),
}

pub fn run(
    file: String,
    current: String,
    mode: Mode<'_>,
    scope: Option<&str>,
    adapter: Option<&Path>,
) -> Result<i32, String> {
    Hosts::check_local(&file, &current)?;
    let mut signals = Signals::new()?;
    let runtime = Runtime::new()?;
    let mut state = State::new(file.clone(), current.clone());
    if let Some(name) = scope {
        state.configure(name)?;
    }
    let login = matches!(mode, Mode::Login);
    let client = match mode {
        Mode::Follow(program, path_only) => {
            state.service = !state.scope.is_empty();
            state.save(&runtime.dir)?;
            let child = launch(
                &runtime,
                &file,
                &current,
                Local::Program(program),
                path_only,
                None,
            )?;
            return match adapter {
                Some(path) => {
                    crate::adapter::follow(path, &runtime.dir, || child.follow(&mut signals))
                }
                None => child.follow(&mut signals),
            };
        }
        Mode::Client(local, path_only) => Some((local, path_only)),
        Mode::Enter | Mode::Login => None,
    };
    let tty = Terminal::new()?;
    if !tty.enabled() && client.is_none() {
        return Err("a terminal is required, use pxsh exec for one command".into());
    }
    state.service = !tty.enabled() && !state.scope.is_empty();
    state.save(&runtime.dir)?;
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
        scoped: !state.scope.is_empty(),
        standalone: client.is_some(),
        login,
        editing: false,
        picker: None,
        line: Vec::new(),
        exit: None,
    };
    if let Some((local, path_only)) = client {
        session.start_local(local, path_only)?;
    } else {
        session.ensure_shell(&current)?;
    }
    if session.tty.enabled() {
        session.say(&format!("{}  ·  pxsh help", session.status()));
        session.sync(true)?;
    }
    session.events(&mut signals, changes, Adapter::start(adapter))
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
            '\\' if quoted != Some('\'') => word.push(chars.next().ok_or("incomplete escape")?),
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
        return Err("unclosed quote".into());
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
