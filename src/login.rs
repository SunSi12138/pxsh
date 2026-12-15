//! Linux login(1) 用 -pxsh 作为 argv[0]。终端也可能直接启动 $SHELL 或传 -l。
use crate::{default_host, platform, session, sys, LOCAL};
use std::{
    env,
    ffi::OsString,
    io::{self, IsTerminal},
    os::unix::process::CommandExt,
    path::Path,
};

fn incoming() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|v| !v.is_empty()))
}

pub fn shell_invocation(args: &[OsString]) -> bool {
    match args.first().and_then(|s| s.to_str()) {
        None if args.is_empty() => env::var_os("SHELL")
            .is_some_and(|p| Path::new(&p).file_name().is_some_and(|n| n == "pxsh")),
        Some(
            "-c" | "-lc" | "-cl" | "-ic" | "-ci" | "-s" | "-l" | "--login" | "-i" | "-il" | "-li"
            | "--noprofile" | "--norc",
        ) => true,
        _ => false,
    }
}

fn native(args: &[OsString], login: bool) -> Result<i32, String> {
    let mut bash = platform::native_bash(None, login)?;
    Err(format!(
        "cannot start local Bash: {}",
        bash.args(args).exec()
    ))
}

pub fn start(args: &[OsString], login: bool) -> Result<i32, String> {
    // 远程登录本机、SSH 单次命令和管道不显示菜单，也不自动连接其他主机。
    if incoming()
        || !args
            .iter()
            .all(|a| matches!(a.to_str(), Some("-l" | "--login" | "-i" | "-il" | "-li")))
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || !io::stderr().is_terminal()
    {
        return native(args, login);
    }

    let mut rescue = false;
    loop {
        let target = if rescue {
            Ok(LOCAL.into())
        } else {
            default_host(true)
        };
        match target
            .and_then(|host| session::run(String::new(), host, session::Mode::Login, None, None))
        {
            Ok(code @ (126 | 255)) => sys::send(
                2,
                format!("pxsh: terminal or connection failed ({code})\n").as_bytes(),
            )?,
            Ok(code) => return Ok(code),
            Err(e) if rescue => {
                // 明确选择本机后，会话目录不可写时仍可进入原生 Bash 修复。
                sys::send(
                    2,
                    format!("pxsh: {e}, starting standalone local Bash\n").as_bytes(),
                )?;
                return native(&[], true);
            }
            Err(e) => sys::send(2, format!("pxsh: {e}\n").as_bytes())?,
        }
        // 失败后丢弃终端内未处理的输入，避免积压的命令被当作本地操作。
        // SAFETY: stdin 是当前交互终端，tcflush 不使用指针。
        unsafe {
            libc::tcflush(0, libc::TCIFLUSH);
        }
        rescue = loop {
            sys::send(2, "Choose local, retry or exit> ".as_bytes())?;
            let mut line = String::new();
            if io::stdin()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?
                == 0
            {
                return Ok(1);
            }
            match line.trim() {
                "retry" => break false,
                "local" => break true,
                "exit" => return Ok(1),
                _ => continue,
            }
        };
    }
}
