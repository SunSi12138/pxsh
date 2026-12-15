use crate::hosts;
use std::{
    env,
    ffi::{CString, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

fn private_dir(dir: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    dir.is_absolute()
        && dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
}

fn absolute_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

pub fn runtime_root() -> Result<PathBuf, String> {
    let runtime = absolute_env("XDG_RUNTIME_DIR").filter(|dir| {
        CString::new(dir.as_os_str().as_bytes()).is_ok_and(|path| {
            // SAFETY: path is NUL-terminated and lives throughout access().
            unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
        })
    });
    let base = match runtime {
        Some(dir) => dir,
        None => {
            let cache = absolute_env("XDG_CACHE_HOME")
                .or_else(|| absolute_env("HOME").map(|home| home.join(".cache")))
                .ok_or("set HOME to an absolute path")?;
            fs::create_dir_all(&cache)
                .map_err(|e| format!("cannot create cache directory: {e}"))?;
            cache
        }
    };
    let dir = base.join("pxsh");
    if let Err(e) = DirBuilder::new().mode(0o700).create(&dir) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(format!("cannot create session root: {e}"));
        }
    }
    if !private_dir(&dir) {
        return Err(format!(
            "session directory must be owned by you and have mode 0700: {}",
            dir.display()
        ));
    }
    Ok(dir)
}

pub struct Selection {
    pub dir: PathBuf,
    pub current: bool,
}

// A local pane exposes the control directory without enabling Bash forwarding.
// Never fall through to a different service if an inherited session has expired.
pub fn select() -> Result<Selection, String> {
    if let Some(path) = env::var_os("PXSH_SESSION_DIR").or_else(|| env::var_os("PXSH_CONTROL_DIR"))
    {
        let dir = PathBuf::from(path);
        if !dir.is_absolute() || !dir.join("live").is_file() {
            return Err("current pxsh session is invalid or has ended".into());
        }
        return Ok(Selection { dir, current: true });
    }
    let mut only = None;
    for entry in fs::read_dir(runtime_root()?).map_err(|e| e.to_string())? {
        let dir = entry.map_err(|e| e.to_string())?.path();
        if !State::load(&dir).is_ok_and(|state| state.service) {
            continue;
        }
        if only.is_some() {
            return Err("multiple services found. Run this inside the target session".into());
        }
        only = Some(dir);
    }
    Ok(Selection {
        dir: only.ok_or("no scoped service found. Run this inside a pxsh session")?,
        current: false,
    })
}

fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: the borrowed file keeps its descriptor open throughout flock.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn lock(path: &Path, wait: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let flags = if wait { 0 } else { libc::LOCK_NB };
    flock(&file, libc::LOCK_EX | flags)?;
    Ok(file)
}

fn lock_update(dir: &Path, wait: bool) -> io::Result<File> {
    if !private_dir(dir) {
        return Err(io::Error::other(
            "session directory is missing or has invalid permissions",
        ));
    }
    lock(&dir.join("update"), wait)
}

pub fn update_lock(dir: &Path) -> Result<File, String> {
    lock_update(dir, true).map_err(|e| format!("cannot lock session: {e}"))
}

pub struct Runtime {
    pub dir: PathBuf,
    _live: File,
}

impl Runtime {
    pub fn new() -> Result<Self, String> {
        Self::create(&runtime_root()?).map_err(|e| format!("cannot create session: {e}"))
    }

    fn create(root: &Path) -> io::Result<Self> {
        let mut template = root.join("sXXXXXX").into_os_string().into_vec();
        template.push(0);
        // SAFETY: mkdtemp only replaces the six X bytes in this writable C string.
        if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        template.pop();
        let dir = PathBuf::from(OsString::from_vec(template));
        let live = match lock(&dir.join("live"), false) {
            Ok(file) => file,
            Err(e) => {
                let _ = fs::remove_dir_all(dir);
                return Err(e);
            }
        };
        let runtime = Self { dir, _live: live };
        let bin = runtime.dir.join("bin");
        DirBuilder::new().mode(0o700).create(&bin)?;
        symlink(env::current_exe()?, bin.join("bash"))?;
        Ok(runtime)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub enum ScopeKey<'a> {
    Number(usize),
    Value(&'a str),
}

pub struct Route {
    pub number: usize,
    pub value: String,
    pub current: String,
    pub previous: String,
}

pub struct State {
    pub file: String,
    pub scope: String,
    pub service: bool,
    // Sorted by stable number. A vector index is private to one snapshot.
    next_number: usize,
    pub routes: Vec<Route>,
}

const MAX_STATE: usize = 1024 * 1024;
const MAX_SCOPES: usize = 1024;
// Earlier formats used "local" as an SSH alias. Never reinterpret it as this host.
const FORMAT: &str = "pxsh/2\n";
const SCOPED: &str = "pxsh/3\n";
// Persist gaps only after a deletion. Older readers must never renumber a session.
const NUMBERED: &str = "pxsh/4\n";

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "off"
        && name.len() <= 128
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
}

pub fn valid_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

impl State {
    pub fn new(file: String, current: String) -> Self {
        Self {
            file,
            scope: String::new(),
            service: false,
            next_number: 1,
            routes: vec![Route {
                number: 0,
                value: "default".into(),
                current,
                previous: String::new(),
            }],
        }
    }

    pub fn configure(&mut self, name: &str) -> Result<(), String> {
        let name = match name {
            "off" => "",
            s if valid_name(s) => s,
            _ => return Err("scope requires a valid environment variable name".into()),
        };
        if name != self.scope {
            self.scope = name.into();
            self.routes.truncate(1);
            self.next_number = 1;
        }
        Ok(())
    }

    pub fn set_scope(dir: &Path, name: &str) -> Result<Self, String> {
        let _guard = update_lock(dir)?;
        let mut state = Self::load(dir)?;
        state.configure(name)?;
        state.save(dir)?;
        Ok(state)
    }

    pub fn current_id(&self) -> Result<usize, String> {
        // A direct status query must not create a new assignment.
        Ok(self
            .value()?
            .and_then(|value| self.find(&value))
            .map(|index| self.routes[index].number)
            .unwrap_or(0))
    }

    pub fn describe(&self, current: Option<usize>) -> String {
        use std::fmt::Write;
        if self.scope.is_empty() {
            return "Scope  off".into();
        }
        let mut text = format!("Scope  {}", self.scope);
        for route in &self.routes {
            let id = route.number;
            let _ = write!(text, "\n@{id}  {}  {}", route.value, route.current);
            if current == Some(id) {
                text.push_str("  [current]");
            }
        }
        text
    }

    fn find(&self, value: &str) -> Option<usize> {
        self.routes[1..]
            .iter()
            .position(|r| r.value == value)
            .map(|i| i + 1)
    }

    pub fn index(&self, number: usize) -> Result<usize, String> {
        self.routes
            .binary_search_by_key(&number, |r| r.number)
            .map_err(|_| "invalid scope number".into())
    }

    pub fn forget(dir: &Path, current: bool, key: ScopeKey<'_>) -> Result<Option<usize>, String> {
        let _guard = update_lock(dir)?;
        let mut state = Self::load(dir)?;
        if !current && !state.service {
            return Err("the background service has stopped".into());
        }
        let removed = state.remove(key)?;
        if removed.is_some() {
            state.save(dir)?;
        }
        Ok(removed)
    }

    // A concurrent switch can hold the lock throughout its SSH probe. Never
    // stall the event loop or shutdown. Retry the same bounded batch later.
    pub fn try_forget_ids(dir: &Path, ids: &[String]) -> Result<bool, String> {
        let _guard = match lock_update(dir, false) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(format!("cannot lock session: {e}")),
        };
        let mut state = Self::load(dir)?;
        if !state.scope.is_empty() {
            let before = state.routes.len();
            for id in ids {
                state.remove(ScopeKey::Value(id))?;
            }
            if state.routes.len() != before {
                state.save(dir)?;
            }
        }
        Ok(true)
    }

    fn remove(&mut self, key: ScopeKey<'_>) -> Result<Option<usize>, String> {
        if self.scope.is_empty() {
            return Err("scope is disabled for this session".into());
        }
        let index = match key {
            ScopeKey::Number(0) => return Err("cannot forget the default @0".into()),
            ScopeKey::Number(number) => self.index(number).ok(),
            ScopeKey::Value(value) if valid_value(value) => self.find(value),
            ScopeKey::Value(_) => return Err("invalid scope ID".into()),
        };
        Ok(index.map(|i| self.routes.remove(i).number))
    }

    // Under update_lock, return a snapshot index, never a public scope number.
    pub fn register(&mut self, value: &str) -> Result<usize, String> {
        if let Some(id) = self.find(value) {
            return Ok(id);
        }
        if !valid_value(value) {
            return Err("scope ID must be 1-256 UTF-8 bytes without whitespace or controls".into());
        }
        let id = self.routes.len();
        if id > MAX_SCOPES {
            return Err("too many scope IDs".into());
        }
        let number = self.next_number;
        self.next_number = number.checked_add(1).ok_or("scope number exhausted")?;
        self.routes.push(Route {
            number,
            value: value.into(),
            current: self.routes[0].current.clone(),
            previous: String::new(),
        });
        Ok(id)
    }

    pub fn value(&self) -> Result<Option<String>, String> {
        if self.scope.is_empty() {
            return Ok(None);
        }
        let Some(value) = env::var_os(&self.scope).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        value
            .into_string()
            .map(Some)
            .map_err(|_| "scope ID must be UTF-8".into())
    }

    pub fn destination(dir: &Path) -> Result<(String, String), String> {
        // Known IDs never wait for a switch or an SSH probe. Re-read both the
        // variable name and the table under the lock before assigning an ID.
        let mut state = Self::load(dir)?;
        let Some(value) = state.value()? else {
            return Ok((state.file, state.routes.swap_remove(0).current));
        };
        if let Some(id) = state.find(&value) {
            return Ok((state.file, state.routes.swap_remove(id).current));
        }
        let _guard = update_lock(dir)?;
        state = Self::load(dir)?;
        let before = state.routes.len();
        let id = match state.value()? {
            Some(value) => state.register(&value)?,
            None => 0,
        };
        if state.routes.len() != before {
            state.save(dir)?;
        }
        Ok((state.file, state.routes.swap_remove(id).current))
    }

    fn valid(&self) -> bool {
        !self.routes.is_empty()
            && self.routes.len() <= MAX_SCOPES + 1
            && (if self.scope.is_empty() {
                self.routes.len() == 1
            } else {
                valid_name(&self.scope)
            })
            && self.routes.iter().all(|r| {
                valid_value(&r.value)
                    && hosts::valid(&r.current)
                    && (r.previous.is_empty() || hosts::valid(&r.previous))
            })
    }

    pub fn load(dir: &Path) -> Result<Self, String> {
        if !private_dir(dir) {
            return Err("session directory is missing or has invalid permissions".into());
        }
        let mut reader = OpenOptions::new();
        reader
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let live = match reader.open(dir.join("live")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err("session has ended".into()),
            Err(e) => return Err(format!("cannot open session lock: {e}")),
        };
        // Only a conflicting exclusive lock proves the session is still alive.
        match flock(&live, libc::LOCK_SH | libc::LOCK_NB) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Ok(()) => return Err("session has ended".into()),
            Err(e) => return Err(format!("cannot check session lock: {e}")),
        }
        let mut data = String::with_capacity(256);
        reader
            .open(dir.join("state"))
            .and_then(|file| file.take(MAX_STATE as u64 + 1).read_to_string(&mut data))
            .map_err(|e| format!("cannot read session state: {e}"))?;
        if data.len() > MAX_STATE || data.contains(['\0', '\r']) {
            return Err("invalid session state".into());
        }
        let numbered = data.starts_with(NUMBERED);
        let scoped = numbered || data.starts_with(SCOPED);
        let mut fields = data
            .strip_prefix(if numbered {
                NUMBERED
            } else if scoped {
                SCOPED
            } else {
                FORMAT
            })
            .ok_or("incompatible session version. Exit the old session and restart pxsh")?
            .split_terminator('\n');
        let mut next = || fields.next().ok_or("incomplete session state");
        let mut state = State::new(next()?.into(), next()?.into());
        state.routes[0].previous = next()?.into();
        if scoped {
            state.scope = next()?.into();
            if state.scope.is_empty() {
                return Err("invalid session state".into());
            }
            state.service = match next()? {
                "service" => true,
                "tty" => false,
                _ => return Err("invalid session state".into()),
            };
            let number = |s: &str| s.parse::<usize>().map_err(|_| "invalid scope number");
            if numbered {
                state.next_number = number(next()?)?;
                if state.next_number == 0 {
                    return Err("invalid scope number".into());
                }
            }
            while let Ok(field) = next() {
                if state.routes.len() > MAX_SCOPES {
                    return Err("invalid session state".into());
                }
                let (number, value) = if numbered {
                    let n = number(field)?;
                    if n <= state.routes.last().unwrap().number || n >= state.next_number {
                        return Err("invalid scope number".into());
                    }
                    (n, next()?)
                } else {
                    state.next_number += 1;
                    (state.routes.len(), field)
                };
                state.routes.push(Route {
                    number,
                    value: value.into(),
                    current: next()?.into(),
                    previous: next()?.into(),
                });
            }
        }
        if !state.valid() || fields.next().is_some() {
            return Err("invalid session state".into());
        }
        Ok(state)
    }

    // Save only at startup or under update_lock. Readers see a complete snapshot.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        if !self.valid() || self.file.contains(['\0', '\r', '\n']) {
            return Err("invalid session configuration".into());
        }
        let scoped = !self.scope.is_empty();
        let mut data = String::with_capacity(256);
        let numbered = self.next_number != self.routes.len();
        data.push_str(if numbered {
            NUMBERED
        } else if scoped {
            SCOPED
        } else {
            FORMAT
        });
        let mut line = |s: &str| {
            data.push_str(s);
            data.push('\n');
        };
        line(&self.file);
        line(&self.routes[0].current);
        line(&self.routes[0].previous);
        if scoped {
            line(&self.scope);
            line(if self.service { "service" } else { "tty" });
            if numbered {
                line(&self.next_number.to_string());
            }
            for r in &self.routes[1..] {
                if numbered {
                    line(&r.number.to_string());
                }
                line(&r.value);
                line(&r.current);
                line(&r.previous);
            }
        }
        if data.len() > MAX_STATE {
            return Err("session state exceeds 1 MiB".into());
        }
        let tmp = dir.join("state.new");
        // Remove stale temporary files left by an interrupted writer.
        let _ = fs::remove_file(&tmp);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("cannot create session state: {e}"))?;
        file.write_all(data.as_bytes())
            .and_then(|_| fs::rename(&tmp, dir.join("state")))
            .map_err(|e| format!("cannot update session state: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_lock_lasts_until_the_last_descriptor_closes() {
        let run = Runtime::create(&env::temp_dir()).unwrap();
        let path = run.dir.join("update");
        let guard = update_lock(&run.dir).unwrap();
        let duplicate = guard.try_clone().unwrap();
        drop(guard);
        assert_eq!(
            lock(&path, false).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(duplicate);
        let _guard = lock(&path, false).unwrap();
    }

    #[test]
    fn session_requires_a_live_exclusive_lock() {
        let run = Runtime::create(&env::temp_dir()).unwrap();
        State::new(String::new(), "dev".into())
            .save(&run.dir)
            .unwrap();
        assert!(State::load(&run.dir).is_ok());
        let path = run.dir.join("live");
        fs::rename(&path, run.dir.join("held")).unwrap();
        assert_eq!(
            State::load(&run.dir).err().as_deref(),
            Some("session has ended")
        );
        let stale = File::create_new(&path).unwrap();
        flock(&stale, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        assert_eq!(
            State::load(&run.dir).err().as_deref(),
            Some("session has ended")
        );
    }

    #[test]
    fn lock_symlinks_are_rejected() {
        let run = Runtime::create(&env::temp_dir()).unwrap();
        let path = run.dir.join("live");
        fs::rename(&path, run.dir.join("held")).unwrap();
        symlink("held", &path).unwrap();
        let error = State::load(&run.dir).err().unwrap();
        assert!(error.starts_with("cannot open session lock"));
        symlink("held", run.dir.join("update")).unwrap();
        assert_eq!(
            lock(&run.dir.join("update"), false)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ELOOP)
        );
    }

    #[test]
    fn scoped_service_roundtrip() {
        let runtime = Runtime::create(&env::temp_dir()).unwrap();
        let mut state = State::new(String::new(), "dev".into());
        state.configure("_TASK_2").unwrap();
        state.service = true;
        assert_eq!(state.register("default").unwrap(), 1);
        assert_eq!(state.register("default").unwrap(), 1);
        assert_eq!(state.register("对话2").unwrap(), 2);
        for invalid in ["", "a\tb", "a\x1b[0m", "a\u{202e}b", &"x".repeat(257)] {
            assert!(state.register(invalid).is_err());
        }
        state.routes[2].previous = "local".into();
        state.save(&runtime.dir).unwrap();
        let saved = State::load(&runtime.dir).unwrap();
        assert!(saved.service);
        assert_eq!(
            saved.describe(None),
            "Scope  _TASK_2\n@0  default  dev\n@1  default  dev\n@2  对话2  dev"
        );
        assert_eq!(
            saved.describe(Some(1)),
            "Scope  _TASK_2\n@0  default  dev\n@1  default  dev  [current]\n@2  对话2  dev"
        );
        assert_eq!(saved.routes[2].previous, "local");
    }

    #[test]
    fn forget_recovers_capacity_and_preserves_numbers() {
        let runtime = Runtime::create(&env::temp_dir()).unwrap();
        let dir = &runtime.dir;
        let mut state = State::new(String::new(), "dev".into());
        state.configure("TASK_ID").unwrap();
        for i in 1..=MAX_SCOPES {
            state.register(&i.to_string()).unwrap();
        }
        assert!(state.register("extra").is_err());
        state.routes[1].current = "gpu".into();
        state.routes[1].previous = "local".into();
        state.routes[2].previous = "gpu".into();
        state.save(dir).unwrap();
        assert!(fs::read_to_string(dir.join("state"))
            .unwrap()
            .starts_with(SCOPED));
        assert!(State::forget(dir, true, ScopeKey::Number(0)).is_err());
        assert_eq!(
            State::forget(dir, true, ScopeKey::Value("1")).unwrap(),
            Some(1)
        );
        let mut state = State::load(dir).unwrap();
        assert!(state.index(1).is_err());
        assert_eq!(state.routes[state.index(2).unwrap()].previous, "gpu");
        let index = state.register("1").unwrap();
        assert_eq!(state.routes[index].number, MAX_SCOPES + 1);
        assert_eq!(state.routes[index].current, "dev");
        assert!(state.routes[index].previous.is_empty());
        assert!(state.register("extra").is_err());
        state.save(dir).unwrap();
        let state = State::load(dir).unwrap();
        assert_eq!(state.index(MAX_SCOPES + 1).unwrap(), MAX_SCOPES);
    }

    #[test]
    fn session_lifecycle() {
        let run = Runtime::create(&env::temp_dir()).unwrap();
        let dir = run.dir.clone();
        let mut state = State::new("/配置/ssh config".into(), "dev".into());
        state.save(&dir).unwrap();
        let path = dir.join("state");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "pxsh/2\n/配置/ssh config\ndev\n\n"
        );
        assert_eq!(State::load(&dir).unwrap().routes[0].current, "dev");
        state.routes[0].previous = "test".into();
        state.save(&dir).unwrap();
        assert_eq!(State::load(&dir).unwrap().routes[0].previous, "test");
        state.routes[0].current.push('\n');
        assert!(state.save(&dir).is_err());
        assert_eq!(State::load(&dir).unwrap().routes[0].current, "dev");
        for invalid in [
            "foo\nbar\n",
            "/config\ndev\nbash\n/a b\n\n\n\n",
            "\nlocal\n\n",
            "pxsh/2\n\ndev\n-o\n",
            "pxsh/2\n\ninvalid host\n\n",
            "pxsh/3\n\ndev\n\n\n",
            "pxsh/3\n\ndev\n\n9ID\ntty\n",
            "pxsh/3\n\ndev\n\nID\nbad\n",
            "pxsh/3\n\ndev\n\nID\ntty\nalpha\nlocal\n",
            "pxsh/3\n\ndev\n\nID\nservice\na\x1bb\nlocal\n\n",
            "pxsh/3\n\ndev\n\nID\ntty\nalpha\nlocal\n-o\n",
            "pxsh/4\n\ndev\n\nID\ntty\n0\n",
            "pxsh/4\n\ndev\n\nID\ntty\n2\n0\nalpha\nlocal\n\n",
            "pxsh/4\n\ndev\n\nID\ntty\n2\n2\nalpha\nlocal\n\n",
            "pxsh/4\n\ndev\n\nID\ntty\n3\n1\na\nlocal\n\n1\nb\nlocal\n\n",
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(State::load(&dir).is_err());
        }
        drop(run);
        assert!(!dir.exists());
    }
}
