//! Optional, session-local JSON Lines input. No adapter code runs in the Bash namespace.
use crate::{
    state::{self, State},
    sys,
};
use std::{
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
};

// Larger than a maximally escaped scope ID. Discard oversized lines through
// the next newline so a suffix cannot be mistaken for a separate event.
const MAX_LINE: usize = 8192;

#[derive(Default)]
pub struct Adapter {
    child: Option<Child>,
    input: Option<ChildStdout>,
    line: Vec<u8>,
    pending: Vec<String>,
}

impl Adapter {
    pub fn start(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        let mut cmd = Command::new(path);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env_remove("PXSH_SESSION_DIR")
            .env_remove("PXSH_CONTROL_DIR")
            .process_group(0);
        // SAFETY: unblock the controller's signals using only async-signal-safe
        // operations between fork and exec. Kill the adapter if its owner dies.
        unsafe {
            let parent = libc::getpid();
            cmd.pre_exec(move || {
                let mut set = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                if libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut()) != 0
                    || libc::prctl(
                        libc::PR_SET_PDEATHSIG,
                        libc::SIGKILL as libc::c_ulong,
                        0,
                        0,
                        0,
                    ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(mut child) => Self {
                input: child.stdout.take(),
                child: Some(child),
                line: Vec::new(),
                pending: Vec::new(),
            },
            Err(e) => {
                let _ = sys::send(2, format!("pxsh: cannot start adapter: {e}\n").as_bytes());
                Self::default()
            }
        }
    }

    // Apply backpressure instead of buffering more IDs while the lock is held.
    pub fn fd(&self) -> i32 {
        if self.pending.is_empty() {
            self.input.as_ref().map_or(-1, AsRawFd::as_raw_fd)
        } else {
            -1
        }
    }

    pub fn timeout(&self, normal: i32) -> i32 {
        if self.pending.is_empty() {
            normal
        } else {
            25
        }
    }

    pub fn update(&mut self, dir: &Path, readable: bool) {
        if readable {
            self.read();
        }
        if self.pending.is_empty() {
            return;
        }
        match State::try_forget_ids(dir, &self.pending) {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => {
                let _ = sys::send(2, format!("pxsh: adapter update failed: {e}\n").as_bytes());
            }
        }
        self.pending.clear();
    }

    // One bounded read per readiness notification keeps the terminal responsive.
    fn read(&mut self) {
        let Some(input) = &mut self.input else { return };
        let mut buf = [0; 4096];
        let n = match input.read(&mut buf) {
            Ok(0) => {
                self.input = None;
                return;
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return,
            Err(_) => {
                self.input = None;
                return;
            }
        };
        for &byte in &buf[..n] {
            if byte == b'\n' {
                if self.line.len() <= MAX_LINE {
                    if let Some(id) = event(&self.line) {
                        self.pending.push(id);
                    }
                }
                self.line.clear();
            } else if self.line.len() <= MAX_LINE {
                self.line.push(byte);
            }
        }
    }

    pub fn reap(&mut self) {
        if let Some(child) = &mut self.child {
            if let Ok(Some(_)) = child.try_wait() {
                self.child = None;
            }
        }
    }
}

fn event(line: &[u8]) -> Option<String> {
    let mut value = serde_json::from_slice::<serde_json::Value>(line).ok()?;
    if value.get("event")?.as_str()? != "forget" {
        return None;
    }
    match value.get_mut("id")?.take() {
        serde_json::Value::String(id) if state::valid_value(&id) => Some(id),
        _ => None,
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            // SAFETY: this owner has not reaped the group leader. Its process
            // group was created before exec and cannot be the business group.
            if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } != 0 {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

// --follow is a Linux subreaper. Give the adapter its own parent thread so
// waitpid(__WNOTHREAD) in the launcher thread sees only business children.
// Start after launch: the controller never forks panes while this thread exists.
pub fn follow(
    path: &Path,
    dir: &Path,
    wait: impl FnOnce() -> Result<i32, String>,
) -> Result<i32, String> {
    let (stop, wake) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = sys::send(2, format!("pxsh: adapter unavailable: {e}\n").as_bytes());
            return wait();
        }
    };
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
            let mut adapter = Adapter::start(Some(path));
            while adapter.input.is_some() {
                let mut fds = [sys::interest(wake.as_raw_fd()), sys::interest(adapter.fd())];
                if sys::poll(&mut fds, adapter.timeout(-1)).is_err() || fds[0].revents != 0 {
                    return;
                }
                adapter.update(dir, fds[1].revents != 0);
            }
        });
        if let Err(e) = worker {
            let _ = sys::send(2, format!("pxsh: adapter unavailable: {e}\n").as_bytes());
        }
        let result = wait();
        drop(stop);
        result
    })
}
