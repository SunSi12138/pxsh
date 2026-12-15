//! Linux 严格模式。仅在单线程客户端 fork 出的子进程中准备挂载。
use crate::state::Runtime;
use std::env;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;

const BASH: [&str; 2] = ["/bin/bash", "/usr/bin/bash"];
const SELF: &str = "/proc/self/exe";

fn check(rc: libc::c_int, what: &str) -> Result<(), String> {
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("{what}: {}", io::Error::last_os_error()))
    }
}

pub fn executable(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: name 在 access 调用期间持有以 NUL 结尾的路径。
    path.is_file() && unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
}

fn system_bash() -> Result<&'static Path, String> {
    BASH.into_iter()
        .map(Path::new)
        .find(|path| executable(path))
        .ok_or_else(|| "no executable Bash in the standard locations".into())
}

// 在普通登录环境使用系统 Bash。在严格模式内，系统入口已被本程序覆盖，
// 必须使用命名空间里预留的原始 Bash，不能通过 PATH 再次调用转发器。
pub fn native_bash(session: Option<&Path>, login: bool) -> Result<Command, String> {
    let saved = session.map(|dir| dir.join("original-bash"));
    let path = match saved.as_deref().filter(|p| executable(p)) {
        Some(path) => path,
        None => system_bash()?,
    };
    let target = fs::metadata(path).map_err(|e| e.to_string())?;
    let this = fs::metadata(SELF).map_err(|e| e.to_string())?;
    if (target.dev(), target.ino()) == (this.dev(), this.ino()) {
        return Err("local Bash resolves to pxsh, refusing recursion".into());
    }
    let mut cmd = Command::new(path);
    cmd.arg0(if login { "-bash" } else { "bash" });
    if session.is_none() {
        cmd.env("SHELL", path)
            .env_remove("PXSH_CONTROL_DIR")
            .env_remove("PXSH_SESSION_DIR");
    }
    Ok(cmd)
}

fn bind(src: &Path, dest: &Path) -> Result<(), String> {
    let name =
        |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|_| "mount path contains NUL");
    let src = name(src)?;
    let dest = name(dest)?;
    // SAFETY: 路径在调用期间有效，MS_BIND 不使用文件系统类型和数据指针。
    let rc = unsafe {
        libc::mount(
            src.as_ptr(),
            dest.as_ptr(),
            ptr::null(),
            libc::MS_BIND,
            ptr::null(),
        )
    };
    check(rc, "bind mount private Bash")
}

fn proc_write(path: &str, text: &str) -> Result<(), String> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| format!("{path}: {e}"))
}

fn drop_caps() -> Result<(), String> {
    // SAFETY: PR_SET_NO_NEW_PRIVS 接受一个值为 1 的整数和三个零，无指针。
    let zero: libc::c_ulong = 0;
    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            zero,
            zero,
            zero,
        )
    };
    check(rc, "set no_new_privs")?;
    // Linux capability ABI v3，头部为版本、当前线程，数据为两组 3 个 u32。
    let mut header = [0x2008_0522u32, 0];
    let empty = [0u32; 6];
    // SAFETY: 两个缓冲区大小和对齐满足 capset，内核可回写版本号。
    let rc = unsafe { libc::syscall(libc::SYS_capset, header.as_mut_ptr(), empty.as_ptr()) };
    check(rc as libc::c_int, "drop temporary namespace capabilities")
}

/// 发生错误时调用者必须退出当前子进程，不能继续执行本地命令。
pub fn private_bash(local_bash: Option<&Path>) -> Result<(), String> {
    let bash = system_bash()?;
    let source = fs::read_link(SELF).map_err(|e| format!("{SELF}: {e}"))?;
    let exe = fs::metadata(SELF).map_err(|e| format!("{SELF}: {e}"))?;
    // SAFETY: 无指针参数，两个命名空间必须同时创建成功。
    let (uid, gid, rc) = unsafe {
        (
            libc::getuid(),
            libc::getgid(),
            libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS),
        )
    };
    check(rc, "create private user and mount namespaces")?;
    proc_write("/proc/self/setgroups", "deny")?;
    proc_write("/proc/self/uid_map", &format!("{uid} {uid} 1\n"))?;
    proc_write("/proc/self/gid_map", &format!("{gid} {gid} 1\n"))?;
    // SAFETY: 递归切断挂载传播，只需提供根目录的 C 字符串。
    let rc = unsafe {
        libc::mount(
            ptr::null(),
            c"/".as_ptr(),
            ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            ptr::null(),
        )
    };
    check(rc, "make mounts private")?;
    if let Some(dest) = local_bash {
        bind(bash, dest)?;
    }
    // 合并 /usr 的系统上两个入口可能是同一个文件。挂载后验证运行中的文件身份。
    let same = |m: &fs::Metadata| (m.dev(), m.ino()) == (exe.dev(), exe.ino());
    for path in BASH {
        let info = match fs::metadata(path) {
            Ok(info) => info,
            Err(e) if e.kind() == io::ErrorKind::NotFound && Path::new(path) != bash => continue,
            Err(e) => return Err(format!("{path}: {e}")),
        };
        if !same(&info) {
            bind(&source, Path::new(path))?;
            if !fs::metadata(path).as_ref().is_ok_and(same) {
                return Err(format!("cannot verify private Bash entry {path}"));
            }
        }
    }
    drop_caps()
}

// 顶层 CLI 可能是 Bash 启动脚本。仅识别明确的 shebang，不解析脚本内容。
fn bash_launcher(program: &str, path: &OsStr) -> Option<PathBuf> {
    let file = if program.contains('/') {
        let p = PathBuf::from(program);
        if !executable(&p) {
            return None;
        }
        p
    } else {
        env::split_paths(path)
            .map(|d| d.join(program))
            .find(|p| executable(p))?
    };
    let mut head = [0; 32];
    let n = File::open(&file).ok()?.read(&mut head).ok()?;
    match head[..n].split(|&b| b == b'\n').next()? {
        b"#!/bin/bash" | b"#!/usr/bin/bash" | b"#!/usr/bin/env bash" => Some(file),
        _ => None,
    }
}

pub enum Local<'a> {
    Shell,
    Program(&'a [String]),
}

pub fn configure_local(
    run: &Runtime,
    path_only: bool,
    local: Local<'_>,
) -> Result<Command, String> {
    let original_path = env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let bin = run.dir.join("bin");
    let path =
        env::join_paths(std::iter::once(bin.clone()).chain(env::split_paths(&original_path)))
            .map_err(|_| "session path contains the PATH separator")?;
    let saved = run.dir.join("original-bash");
    // Start the outer shell from the saved Bash so only its children use the shim.
    let local_bash = || -> Result<Command, String> {
        let path = if path_only { system_bash()? } else { &saved };
        let mut cmd = Command::new(path);
        cmd.arg0("bash");
        Ok(cmd)
    };
    let mut command = match local {
        Local::Shell => local_bash()?,
        Local::Program([]) => return Err("missing local program".into()),
        Local::Program([program, args @ ..]) => {
            let mut cmd = if let Some(script) = bash_launcher(program, &original_path) {
                let mut cmd = local_bash()?;
                cmd.arg("--").arg(script);
                cmd
            } else {
                Command::new(program)
            };
            cmd.args(args);
            cmd
        }
    };
    if !path_only {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&saved)
            .map_err(|e| format!("create Bash placeholder: {e}"))?;
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err("invalid Bash placeholder type".into());
        }
        private_bash(Some(&saved)).map_err(|e| {
            format!("{e}. Stopped. With --path only PATH and SHELL are forwarded. Absolute paths run locally")
        })?;
    }
    command
        .env_remove("PXSH_CONTROL_DIR")
        .env("PXSH_SESSION_DIR", &run.dir)
        .env("SHELL", bin.join("bash"))
        .env("PATH", path);
    Ok(command)
}
