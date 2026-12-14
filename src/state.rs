use crate::hosts;
use std::{
    env,
    ffi::{CString, OsString},
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub fn valid_id(id: &str) -> bool {
    id.len() == 7 && id.starts_with('s') && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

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
                .ok_or("HOME 未设置为绝对路径")?;
            fs::create_dir_all(&cache).map_err(|e| format!("创建缓存目录: {e}"))?;
            cache
        }
    };
    let dir = base.join("pxsh");
    if let Err(e) = DirBuilder::new().mode(0o700).create(&dir) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(format!("创建会话根目录: {e}"));
        }
    }
    if !private_dir(&dir) {
        return Err(format!(
            "会话目录须由自己持有且权限为 0700: {}",
            dir.display()
        ));
    }
    Ok(dir)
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
    if wait {
        file.lock()?;
    } else {
        file.try_lock()?;
    }
    Ok(file)
}

pub fn update_lock(dir: &Path) -> Result<File, String> {
    if !private_dir(dir) {
        return Err("会话不存在或目录权限不正确".into());
    }
    lock(&dir.join("update"), true).map_err(|e| format!("锁定会话: {e}"))
}

pub struct Runtime {
    pub dir: PathBuf,
    pub id: String,
    _live: File,
}

impl Runtime {
    pub fn new() -> Result<Self, String> {
        Self::create(&runtime_root()?).map_err(|e| format!("创建会话: {e}"))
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
        let id = dir.file_name().unwrap().to_string_lossy().into_owned();
        let live = match lock(&dir.join("live"), false) {
            Ok(file) => file,
            Err(e) => {
                let _ = fs::remove_dir_all(dir);
                return Err(e);
            }
        };
        let runtime = Self {
            dir,
            id,
            _live: live,
        };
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

pub struct State {
    pub file: String,
    pub current: String,
    pub previous: String,
}

// 只记录配置路径和前后两个目标，不写入命令或环境变量。
const MAX_STATE: usize = 1024 * 1024;
// 旧会话中的 local 是 SSH 别名，不能被新版转发器解释为本机。
const FORMAT: &str = "pxsh/2\n";

impl State {
    fn valid_targets(&self) -> bool {
        hosts::valid(&self.current) && (self.previous.is_empty() || hosts::valid(&self.previous))
    }

    pub fn load(dir: &Path) -> Result<Self, String> {
        if !private_dir(dir) {
            return Err("会话不存在或目录权限不正确".into());
        }
        let mut reader = OpenOptions::new();
        reader
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let live = reader.open(dir.join("live")).map_err(|_| "会话已结束")?;
        if !matches!(live.try_lock_shared(), Err(TryLockError::WouldBlock)) {
            return Err("会话已结束".into());
        }
        let mut data = String::with_capacity(256);
        reader
            .open(dir.join("state"))
            .and_then(|file| file.take(MAX_STATE as u64 + 1).read_to_string(&mut data))
            .map_err(|e| format!("读取会话: {e}"))?;
        if data.len() > MAX_STATE || data.contains(['\0', '\r']) {
            return Err("会话记录无效".into());
        }
        let mut fields = data
            .strip_prefix(FORMAT)
            .ok_or("会话版本不兼容，请退出旧会话后重新启动 pxsh")?
            .split_terminator('\n');
        let mut next = || fields.next().map(str::to_owned).ok_or("会话记录不完整");
        let state = Self {
            file: next()?,
            current: next()?,
            previous: next()?,
        };
        if !state.valid_targets() || fields.next().is_some() {
            return Err("会话记录无效".into());
        }
        Ok(state)
    }

    // 仅在新会话初始化或持有 update_lock 时调用。读者只会看到完整的快照。
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let mut data = String::with_capacity(256);
        data.push_str(FORMAT);
        for field in [&self.file, &self.current, &self.previous] {
            if field.contains(['\0', '\r', '\n']) {
                return Err("会话配置含无效字符".into());
            }
            data.push_str(field);
            data.push('\n');
        }
        if !self.valid_targets() || data.len() > MAX_STATE {
            return Err("会话记录无效".into());
        }
        let tmp = dir.join("state.new");
        // 先清除上次中途退出的写入者遗留的临时文件，再以独占方式新建。
        let _ = fs::remove_file(&tmp);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("创建会话记录: {e}"))?;
        file.write_all(data.as_bytes())
            .and_then(|_| fs::rename(&tmp, dir.join("state")))
            .map_err(|e| format!("更新会话: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle() {
        let run = Runtime::create(&env::temp_dir()).unwrap();
        let dir = run.dir.clone();
        assert!(valid_id(&run.id));
        assert!(!valid_id("s123/45"));
        let mut state = State {
            file: "/配置/ssh config".into(),
            current: "dev".into(),
            previous: String::new(),
        };
        state.save(&dir).unwrap();
        let path = dir.join("state");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "pxsh/2\n/配置/ssh config\ndev\n\n"
        );
        assert_eq!(State::load(&dir).unwrap().current, state.current);
        state.previous = "test".into();
        state.save(&dir).unwrap();
        assert_eq!(State::load(&dir).unwrap().previous, state.previous);
        state.current.push('\n');
        assert!(state.save(&dir).is_err());
        assert_eq!(State::load(&dir).unwrap().current, "dev");
        for invalid in [
            "foo\nbar\n",
            "/config\ndev\nbash\n/a b\n\n\n\n",
            "\nlocal\n\n",
            "pxsh/2\n\ndev\n-o\n",
            "pxsh/2\n\ninvalid host\n\n",
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(State::load(&dir).is_err());
        }
        drop(run);
        assert!(!dir.exists());
    }
}
