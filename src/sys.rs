//! Linux process and terminal primitives. Pane launches are single-threaded:
//! forked children always exec or _exit and never drop the parent's runtime.
use libc::{self as c, pid_t};
use std::{
    ffi::CString,
    fs::File,
    io::{self, IsTerminal, Read},
    mem::{size_of, zeroed},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Command, Stdio},
    ptr,
    time::{Duration, Instant},
};

fn os_error() -> String {
    io::Error::last_os_error().to_string()
}

fn owned(fd: RawFd) -> Result<File, String> {
    if fd < 0 {
        return Err(os_error());
    }
    // SAFETY: callers transfer the sole ownership of a new descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn interest(fd: RawFd) -> c::pollfd {
    c::pollfd {
        fd,
        events: c::POLLIN,
        revents: 0,
    }
}
pub fn poll(fds: &mut [c::pollfd], timeout: i32) -> Result<bool, String> {
    loop {
        // SAFETY: poll receives exactly the writable slice length.
        let n = unsafe { c::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if n >= 0 {
            return Ok(n != 0);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(os_error());
        }
    }
}

pub fn send(fd: RawFd, mut data: &[u8]) -> Result<(), String> {
    while !data.is_empty() {
        // SAFETY: data stays valid until write returns.
        let n = unsafe { c::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            return Err(os_error());
        }
        data = &data[n as usize..];
    }
    Ok(())
}

fn mask(list: &[i32]) -> c::sigset_t {
    // SAFETY: initialize the native sigset before reading it.
    unsafe {
        let mut set = zeroed();
        c::sigemptyset(&mut set);
        for &s in list {
            c::sigaddset(&mut set, s);
        }
        set
    }
}

pub struct Signals {
    pub file: File,
    original: c::sigset_t,
}
impl Signals {
    pub fn new() -> Result<Self, String> {
        let set = mask(&[
            c::SIGCHLD,
            c::SIGWINCH,
            c::SIGHUP,
            c::SIGINT,
            c::SIGTERM,
            c::SIGQUIT,
        ]);
        // SAFETY: the signal mask is per thread; this is the only thread.
        unsafe {
            let file = owned(c::signalfd(-1, &set, c::SFD_CLOEXEC | c::SFD_NONBLOCK))?;
            let mut original = zeroed();
            c::signal(c::SIGCHLD, c::SIG_DFL);
            if c::sigprocmask(c::SIG_BLOCK, &set, &mut original) != 0 {
                return Err(os_error());
            }
            Ok(Self { file, original })
        }
    }

    pub fn next(&mut self) -> Result<Option<i32>, String> {
        let mut buf = [0u8; size_of::<c::signalfd_siginfo>()];
        match self.file.read(&mut buf) {
            // The first field of signalfd_siginfo is the native u32 ssi_signo.
            Ok(n) if n == buf.len() => Ok(Some(i32::from_ne_bytes(buf[..4].try_into().unwrap()))),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            _ => Err("cannot read signal".into()),
        }
    }
}
impl Drop for Signals {
    fn drop(&mut self) {
        // SAFETY: original is the initialized pre-session signal mask.
        unsafe {
            c::sigprocmask(c::SIG_SETMASK, &self.original, ptr::null_mut());
        }
    }
}

pub fn watch(dir: &Path) -> Option<File> {
    let name = CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: fd is live and name is a terminated directory name.
    unsafe {
        let file = owned(c::inotify_init1(c::IN_NONBLOCK | c::IN_CLOEXEC)).ok()?;
        let id = c::inotify_add_watch(
            file.as_raw_fd(),
            name.as_ptr(),
            c::IN_MOVED_TO | c::IN_DELETE_SELF,
        );
        (id >= 0).then_some(file)
    }
}

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()
}

pub struct Terminal {
    saved: Option<c::termios>,
    size: c::winsize,
}
impl Terminal {
    pub fn new() -> Result<Self, String> {
        // SAFETY: winsize and termios are C structs with valid all-zero representations.
        unsafe {
            let mut tty = Self {
                saved: None,
                size: zeroed(),
            };
            if interactive() {
                let mut old = zeroed();
                if c::tcgetattr(0, &mut old) < 0 {
                    return Err(os_error());
                }
                let mut raw = old;
                c::cfmakeraw(&mut raw);
                if c::tcsetattr(0, c::TCSANOW, &raw) < 0 {
                    return Err(os_error());
                }
                tty.saved = Some(old);
                tty.resize();
            }
            Ok(tty)
        }
    }
    pub fn enabled(&self) -> bool {
        self.saved.is_some()
    }
    pub fn resize(&mut self) {
        // SAFETY: TIOCGWINSZ writes one winsize.
        unsafe {
            c::ioctl(0, c::TIOCGWINSZ, &mut self.size);
        }
    }
    pub fn resize_child(&self, fd: RawFd) {
        // SAFETY: TIOCSWINSZ reads one winsize.
        unsafe {
            c::ioctl(fd, c::TIOCSWINSZ, &self.size);
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(old) = &self.saved {
            // SAFETY: restore the unmodified attributes from tcgetattr.
            unsafe {
                c::tcsetattr(0, c::TCSANOW, old);
            }
        }
    }
}

pub struct Child {
    pid: pid_t,
    pub pty: Option<File>,
}

pub fn subreaper() -> Result<(), String> {
    // SAFETY: PR_SET_CHILD_SUBREAPER only reads the integer flag.
    let zero: c::c_ulong = 0;
    if unsafe { c::prctl(c::PR_SET_CHILD_SUBREAPER, 1 as c::c_ulong, zero, zero, zero) } < 0 {
        return Err(format!(
            "cannot follow background processes: {}",
            os_error()
        ));
    }
    Ok(())
}

fn exit_code(status: i32) -> i32 {
    if c::WIFSIGNALED(status) {
        128 + c::WTERMSIG(status)
    } else {
        c::WEXITSTATUS(status)
    }
}

impl Child {
    pub fn spawn(
        tty: Option<&Terminal>,
        make: impl FnOnce() -> Result<Command, String>,
    ) -> Result<Self, String> {
        let mut master = -1;
        // SAFETY: no other threads or held stdio locks. forkpty takes valid
        // snapshots of the original terminal settings. Only the parent returns.
        let (parent, pid) = unsafe {
            let parent = c::getpid();
            let pid = match tty {
                Some(Terminal {
                    saved: Some(old),
                    size,
                }) => c::forkpty(&mut master, ptr::null_mut(), old, size),
                _ => c::fork(),
            };
            (parent, pid)
        };
        if pid < 0 {
            return Err(os_error());
        }
        if pid == 0 {
            // SAFETY: only the child changes its signal state and death signal.
            unsafe {
                if c::prctl(c::PR_SET_PDEATHSIG, c::SIGHUP as c::c_ulong, 0, 0, 0) < 0
                    || c::getppid() != parent
                    || c::sigprocmask(c::SIG_SETMASK, &mask(&[]), ptr::null_mut()) != 0
                {
                    c::_exit(126);
                }
            }
            let error = match make() {
                Ok(mut cmd) => cmd.exec().to_string(),
                Err(e) => e,
            };
            let _ = send(2, format!("pxsh: {error}\n").as_bytes());
            // SAFETY: never run the parent session's destructors after fork.
            unsafe {
                c::_exit(126);
            }
        }
        let mut child = Self { pid, pty: None };
        if master >= 0 {
            child.pty = Some(owned(master)?);
            // SAFETY: master is an open PTY owned by child. Close on subsequent execs.
            if unsafe { c::fcntl(master, c::F_SETFD, c::FD_CLOEXEC) } < 0 {
                return Err(os_error());
            }
        }
        Ok(child)
    }
    pub fn fd(&self) -> RawFd {
        self.pty.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
    pub fn signal(&self, sig: i32) {
        if self.pid > 0 {
            // SAFETY: the PID remains ours until waitpid reaps it.
            unsafe {
                c::kill(self.pid, sig);
            }
        }
    }
    fn wait(&mut self, flags: i32) -> Result<Option<i32>, String> {
        let mut status = 0;
        loop {
            // SAFETY: status is writable and pid is an unreaped direct child.
            let ret = unsafe { c::waitpid(self.pid, &mut status, flags) };
            if ret == 0 {
                return Ok(None);
            }
            if ret > 0 {
                self.pid = -1;
                return Ok(Some(exit_code(status)));
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if e.raw_os_error() == Some(c::ECHILD) {
                self.pid = -1;
            }
            return Err(e.to_string());
        }
    }
    pub fn status(&mut self) -> Result<Option<i32>, String> {
        self.wait(c::WNOHANG)
    }

    // --follow is the only mode with a single launcher and no managed panes.
    // Reap all adopted children, including replacements started by an updater.
    pub fn follow(mut self, signals: &mut Signals) -> Result<i32, String> {
        let mut adopted = false;
        let mut last = 0;
        loop {
            let mut status = 0;
            // SAFETY: status is writable. Exclude the optional adapter owned
            // by the other thread, including its exit status and lifetime.
            let pid = unsafe { c::waitpid(-1, &mut status, c::WNOHANG | c::__WNOTHREAD) };
            if pid > 0 {
                let code = exit_code(status);
                if pid == self.pid {
                    self.pid = -1;
                    if code != 0 {
                        return Ok(code);
                    }
                } else {
                    last = code;
                }
                continue;
            }
            if pid < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(c::EINTR) => continue,
                    Some(c::ECHILD) if adopted => return Ok(last),
                    Some(c::ECHILD) => {
                        return Err(
                            "--follow found no live descendants, check for an existing service"
                                .into(),
                        )
                    }
                    _ => return Err(e.to_string()),
                }
            }
            // waitpid returned zero, so at least one child is still running.
            adopted |= self.pid < 0;
            poll(&mut [interest(signals.file.as_raw_fd())], -1)?;
            while let Some(sig) = signals.next()? {
                if !matches!(sig, c::SIGCHLD | c::SIGWINCH) {
                    return Ok(128 + sig);
                }
            }
        }
    }

    // SIGCHLD is blocked before spawning. It remains pending even if a child
    // exits in the gap between waitpid and sigtimedwait. The main loop reaps
    // all children after a synchronous probe, including coalesced notifications.
    fn wait_until(&mut self, limit: Duration, interruptible: bool) -> Result<Option<i32>, String> {
        let end = Instant::now() + limit;
        let set = if interruptible {
            mask(&[c::SIGCHLD, c::SIGINT, c::SIGTERM, c::SIGHUP, c::SIGQUIT])
        } else {
            mask(&[c::SIGCHLD])
        };
        loop {
            if let Some(code) = self.status()? {
                return Ok(Some(code));
            }
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let timeout = c::timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: left.subsec_nanos() as _,
            };
            // SAFETY: initialized mask and relative timeout, siginfo is optional.
            let sig = unsafe { c::sigtimedwait(&set, ptr::null_mut(), &timeout) };
            if sig > 0 && sig != c::SIGCHLD {
                // SAFETY: the signal remains blocked. Feed it back to the main
                // signalfd so normal session cleanup still runs.
                unsafe {
                    c::raise(sig);
                }
                return Err("SSH probe cancelled".into());
            }
            if sig < 0 {
                match io::Error::last_os_error().kind() {
                    io::ErrorKind::WouldBlock => return self.status(),
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(os_error()),
                }
            }
        }
    }
}
impl Drop for Child {
    fn drop(&mut self) {
        self.pty.take();
        if self.pid <= 0 {
            return;
        }
        self.signal(c::SIGHUP);
        if self
            .wait_until(Duration::from_millis(250), false)
            .ok()
            .flatten()
            .is_none()
            && self.pid > 0
        {
            self.signal(c::SIGKILL);
            let _ = self.wait(0);
        }
    }
}

pub fn probe(mut cmd: Command) -> Result<(), String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    let mut child = Child::spawn(None, || Ok(cmd))?;
    match child.wait_until(Duration::from_secs(14), true)? {
        Some(0) => Ok(()),
        Some(n) => Err(format!("SSH probe exited with status {n}")),
        None => Err("SSH probe timed out".into()),
    }
}

// Run the parser after installing the same mounts as a strict session.
fn ssh_config(path: Option<&Path>, file: &str, strict: bool) -> Result<(), String> {
    // Bound diagnostics without waiting for EOF from a wrapper's descendants.
    let (mut errors, writer) = UnixStream::pair().map_err(|e| e.to_string())?;
    writer.set_nonblocking(true).map_err(|e| e.to_string())?;
    errors.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut child = Child::spawn(None, || {
        if strict {
            if let Err(e) = crate::platform::private_bash(None) {
                if path.is_none() {
                    send(2, b"[!] ssh not found in PATH\n")?;
                }
                return Err(format!("strict mode unavailable: {e}"));
            }
            send(1, b"[OK] private mounts and Bash paths\n")?;
        }
        let mut cmd = Command::new(path.ok_or("ssh not found in PATH")?);
        if !file.is_empty() {
            cmd.args(["-F", file]);
        }
        // Avoid hostname canonicalization and local Match exec commands.
        cmd.args(["-G", "-T", "-o", "CanonicalizeHostname=no"])
            .args(["--", "127.0.0.1"])
            .env("SHELL", "/bin/false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(OwnedFd::from(writer));
        Ok(cmd)
    })?;
    match child.wait_until(Duration::from_secs(3), true)? {
        Some(0) => Ok(()),
        None => Err("ssh -G timed out".into()),
        Some(code) => {
            let mut buf = [0; 8192];
            let n = errors.read(&mut buf).unwrap_or(0);
            let msg = String::from_utf8_lossy(&buf[..n]);
            Err(if msg.trim().is_empty() {
                format!("configuration check exited with status {code}")
            } else {
                msg.trim().to_owned()
            })
        }
    }
}

pub fn doctor(file: &str) -> Result<bool, String> {
    let ssh = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join("ssh"))
        .find(|p| crate::platform::executable(p));
    if let Some(path) = &ssh {
        crate::output(format_args!("[OK] {}\n", path.display()))?;
    }
    let _signals = Signals::new()?;
    let check = |strict| ssh_config(ssh.as_deref(), file, strict);
    let mut ok = true;
    match check(true) {
        Ok(()) => crate::output(format_args!("[OK] OpenSSH configuration (strict mode)\n"))?,
        Err(_) if ssh.is_none() => ok = false, // Child::spawn reported the missing client.
        Err(e) => {
            let system_error = file.is_empty()
                && e.lines().any(|line| {
                    line.starts_with("Bad owner or permissions on /etc/ssh/ssh_config.d/")
                        || line == "Bad owner or permissions on /etc/ssh/ssh_config"
                });
            // Only blame the namespace if the same configuration works outside it.
            if system_error && check(false).is_ok() {
                send(
                    2,
                    b"[WARN] System SSH configuration ownership mismatch in strict mode\n",
                )?;
                send(2, format!("       {e}\n").as_bytes())?;
                send(2, b"       Suggested: pxsh -F ~/.ssh/config run HOST ... (skips system configuration)\n")?;
            } else {
                ok = false;
                let context = if system_error {
                    "inside and outside strict mode"
                } else {
                    "in strict mode"
                };
                send(2, format!("[!] Check failed {context}: {e}\n").as_bytes())?;
            }
        }
    }
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes two fresh descriptors on success.
    if unsafe {
        c::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
        )
    } == 0
    {
        drop((owned(master)?, owned(slave)?));
        crate::output(format_args!("[OK] PTY\n"))?;
    } else {
        ok = false;
        let _ = send(2, "[!] PTY unavailable\n".as_bytes());
    }
    Ok(ok)
}

pub fn keyboard(buf: &mut [u8]) -> Result<usize, String> {
    // SAFETY: the caller supplies a writable buffer; do not prefetch past its end.
    let n = unsafe { c::read(0, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(os_error())
    } else {
        Ok(n as usize)
    }
}
