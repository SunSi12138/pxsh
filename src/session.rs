use crate::{
    hosts::Hosts,
    platform::{self, Local},
    ssh,
    state::{self, Route, Runtime, State},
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

fn launch(
    runtime: &Runtime,
    file: &str,
    host: &str,
    local: Local<'_>,
    path_only: bool,
    tty: Option<&Terminal>,
) -> Result<Child, String> {
    probe(file, host).map_err(|e| format!("目标不可用 {host} ({e})"))?;
    if path_only {
        let _ = sys::send(
            2,
            "pxsh: PATH 模式只转发通过 PATH 或 SHELL 调用的 Bash。\n".as_bytes(),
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
        _ => return Err("用法 pxsh switch [@编号 | --id 标识] HOST".into()),
    };
    let session = state::select()?;
    let (id, route) = change_target(&session.dir, session.current, target, host, &[])?;
    if matches!(target, Target::Current) && id == 0 {
        Ok(route.current)
    } else {
        Ok(format!("@{id}  {}  {}", route.value, route.current))
    }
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
        return Err("后台服务已结束".into());
    }
    let id = match target {
        Target::Current => match state.value()? {
            Some(value) => state.register(&value)?,
            None if current => 0,
            None => return Err("请用 @编号 或 --id 标识 指定对话，@0 为默认目标".into()),
        },
        Target::Number(id) => id,
        Target::Value(_) if state.scope.is_empty() => return Err("当前会话未启用 scope".into()),
        Target::Value(value) => state.register(value)?,
    };
    let route = state.routes.get_mut(id).ok_or("无效的会话编号")?;
    let next = if destination == "-" {
        if route.previous.is_empty() {
            return Err("没有上一个目标".into());
        }
        std::mem::take(&mut route.previous)
    } else {
        Hosts::target(destination)?
    };
    if next != route.current {
        Hosts::check_local(&state.file, &next)?;
        // 已经打开的交互终端可以直接恢复，不要求重新通过非交互认证。
        if id != 0 || !retained.iter().any(|p| p.host.as_ref() == Some(&next)) {
            probe(&state.file, &next)
                .map_err(|e| format!("switch failed: {}，仍使用 {} ({e})", next, route.current))?;
        }
        route.previous = std::mem::replace(&mut route.current, next);
        state.save(dir)?;
    } else if id == before {
        state.save(dir)?;
    }
    Ok((id, state.routes.swap_remove(id)))
}

enum Picker {
    Scope,
    Host(usize, Hosts),
}

fn scope_id(s: &str) -> Result<usize, String> {
    let s = s.strip_prefix('@').unwrap_or(s);
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err("无效的会话编号".into());
    }
    s.parse().map_err(|_| "无效的会话编号".into())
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
            "本地程序"
        } else if self.current == LOCAL {
            "本地终端"
        } else {
            "SSH"
        };
        let role = if self.scoped { "  · 默认 @0" } else { "" };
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
            // The local pane can manage this session without forwarding Bash.
            let mut shell = platform::native_bash(None, self.login)?;
            shell.env("PXSH_CONTROL_DIR", &self.runtime.dir);
            shell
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
            Some(Picker::Scope) => "选择会话 (序号或 @编号)> ",
            Some(Picker::Host(..)) => "选择目标 (序号或名称)> ",
            None => "pxsh> ",
        };
        sys::send(2, text.as_bytes())
    }
    fn pick(&mut self, picker: Picker) -> Result<(), String> {
        self.picker = Some(picker);
        self.editing = true;
        self.prompt()
    }
    fn pick_host(&mut self, id: usize) -> Result<(), String> {
        if id > 0 && id >= State::load(&self.runtime.dir)?.routes.len() {
            return Err("无效的会话编号".into());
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
        let s = std::str::from_utf8(&self.line).map_err(|_| "控制命令需要 UTF-8")?;
        let args = split(s)?;
        let Some((cmd, rest)) = args.split_first() else {
            return self.redraw();
        };
        if let Some(picker) = picker {
            if !rest.is_empty() {
                return Err("只接受一个选项".into());
            }
            return match picker {
                Picker::Scope => self.pick_host(scope_id(cmd)?),
                Picker::Host(id, hosts) => self.change(id, &crate::select(&hosts, cmd)?),
            };
        }
        match cmd.as_str() {
            "back" => {}
            "quit" | "exit" => {
                self.exit = Some(0);
                return Ok(());
            }
            "status" | "scopes" | "scope" => {
                let state = match rest {
                    [] => State::load(&self.runtime.dir)?,
                    [name] if cmd == "scope" => State::set_scope(&self.runtime.dir, name)?,
                    _ => return Err("用法 scope [NAME|off] · status".into()),
                };
                self.scoped = !state.scope.is_empty();
                if cmd == "status" {
                    self.say(&self.status());
                }
                if self.scoped || cmd != "status" {
                    self.say(&state.describe());
                }
            }
            "list" => self.say(&crate::inventory(&Hosts::read(&self.file)?, false)),
            "switch" | "enter" => match rest {
                [] => {
                    let state = State::load(&self.runtime.dir)?;
                    if state.routes.len() > 1 {
                        self.say(&state.describe());
                        return self.pick(Picker::Scope);
                    }
                    return self.pick_host(0);
                }
                [id] if id.starts_with('@') => return self.pick_host(scope_id(id)?),
                [host] => return self.change(0, host),
                [id, host] if id.starts_with('@') => return self.change(scope_id(id)?, host),
                _ => return Err("用法 switch [@编号] [HOST|-]".into()),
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
                .say("switch [@编号] [HOST|-] · scope [NAME|off] · status · scopes · list · local PROGRAM · back · exit · send ctrl-]"),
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
                    "\n{}\n[ switch · list · status · scope · local PROGRAM · exit · 回车返回 ]",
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
    Follow(&'a [String], bool),
}

pub fn run(
    file: String,
    current: String,
    mode: Mode<'_>,
    scope: Option<&str>,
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
            return child.follow(&mut signals);
        }
        Mode::Client(local, path_only) => Some((local, path_only)),
        Mode::Enter | Mode::Login => None,
    };
    let tty = Terminal::new()?;
    if !tty.enabled() && client.is_none() {
        return Err("enter 需要真实终端，非交互执行请用 pxsh exec".into());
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
