mod hosts;
mod login;
mod platform;
mod remote;
mod session;
mod state;
mod sys;

use hosts::Hosts;
use platform::Local;
use session::Mode;
use state::State;
use std::{
    env,
    ffi::OsString,
    fmt, fs,
    io::{self, IsTerminal},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

const VERSION: &str = concat!("pxsh ", env!("CARGO_PKG_VERSION"));
const LOCAL: &str = "local";
const HELP: &str = r#"Linux SSH 会话切换
  pxsh [enter] [HOST]                     进入 SSH 终端，local 进入本机
  pxsh --login                            登录模式，支持 SSH 别名 pxsh-default
  pxsh use [--path] [HOST]                打开本地终端，后续 Bash 调用使用当前目标
  pxsh list                               列出本机和 SSH 配置中的具体 Host
  pxsh exec HOST 'COMMAND'                在远端执行一条命令
  pxsh run [--path] [--follow] HOST -- PROGRAM [ARGS...]
                                          本地启动程序，后续 Bash 调用走 SSH
                                          --follow 保持会话直到派生的后台进程退出
  pxsh sessions                           查看活动会话
  pxsh switch SESSION HOST                未启用 scope 时可从另一终端切换
  pxsh status SESSION                     查看无终端服务的对话编号和目标
  pxsh switch SESSION @1 HOST             按编号切换服务中的对话，@0 表示默认目标
  pxsh switch SESSION --id VALUE HOST     按标识切换或预先分配目标
  pxsh doctor                             检查严格模式与终端依赖，不连接远端

交互启动时若未配置默认目标，直接进入 local。按 Ctrl+] 输入 switch 选择环境。
enter 和 use 省略 HOST 时优先使用 PXSH_DEFAULT。-F FILE 指定 OpenSSH 配置。
enter 沿用 SSH 登录配置，exec 把命令原样交给 SSH。exit 退出当前终端。
按 Ctrl+] 打开控制栏，支持 switch local、switch HOST、switch -、local PROGRAM、exit。
在命令前加 --scope NAME 或在控制栏输入 scope NAME，按环境变量值区分 Bash 调用。
status 查看编号，switch @1 HOST 切换，scope off 关闭。例 pxsh --scope TASK_ID use dev。
默认用私有挂载转发 Bash。--path 仅覆盖 PATH 与 SHELL，绝对路径仍在本机。
本地程序的直接文件操作及其他进程调用仍在本机。"#;

fn ssh(file: &str, host: &str, request: Option<(&str, bool)>) -> Command {
    let mut ssh = Command::new("ssh");
    if !file.is_empty() {
        ssh.args(["-F", file]);
    }
    if let Some((command, tty)) = request {
        ssh.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "RemoteCommand=none",
        ]);
        ssh.args([if tty { "-tt" } else { "-T" }, "--", host, command]);
    } else {
        // enter 由 OpenSSH 处理 RemoteCommand、RequestTTY 等登录配置。
        ssh.args(["--", host]);
    }
    ssh
}

fn inventory(hosts: &Hosts, numbered: bool) -> String {
    use fmt::Write;
    let mut text = String::from(if numbered {
        "0) local  (本机)\n"
    } else {
        "local  (本机)\n"
    });
    for (i, t) in hosts.list().iter().enumerate() {
        if numbered {
            let _ = write!(text, "{}) ", i + 1);
        }
        let _ = writeln!(text, "{t}");
    }
    text
}
fn select(hosts: &Hosts, input: &str) -> Result<String, String> {
    if input.is_empty() {
        return Err("未选择目标".into());
    }
    if input == "0" {
        return Ok(LOCAL.into());
    }
    if !input.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(input.to_owned());
    }
    input
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| hosts.list().get(i))
        .cloned()
        .ok_or_else(|| "无效序号".into())
}
fn default_host(login: bool) -> Result<String, String> {
    for key in ["PXSH_DEFAULT", "RENV_DEFAULT"] {
        if let Some(s) = env::var_os(key) {
            if !s.is_empty() {
                return Hosts::target(s.to_str().ok_or("默认目标需要 UTF-8")?);
            }
        }
    }
    // 不能让没有明确目标的管道命令因交互默认值变化而在本机运行。
    if !io::stdin().is_terminal() {
        return Err("请指定目标 Host 或设置 PXSH_DEFAULT".into());
    }
    if login && Hosts::read("")?.list().iter().any(|h| h == "pxsh-default") {
        return Ok("pxsh-default".into());
    }
    Ok(LOCAL.into())
}

fn forward(args: Vec<OsString>, login: bool) -> Result<i32, String> {
    let dir = env::var_os("PXSH_SESSION_DIR")
        .map(PathBuf::from)
        .ok_or("没有活动会话，拒绝在本机执行")?;
    let (file, target) = State::destination(&dir)?;
    if target == LOCAL {
        let mut bash = platform::native_bash(Some(&dir), login)?;
        return Err(format!("无法启动本地 Bash: {}", bash.args(args).exec()));
    }
    let mut args = utf8(args)?;
    if login {
        args.insert(0, "-l".into());
    }
    let (line, tty) = remote::bash(&args)?;
    let mut cmd = ssh(&file, &target, Some((&line, tty)));
    // Keep the session shim out of OpenSSH's local helpers.
    if let Some(path) = env::var_os("PATH") {
        let bin = dir.join("bin");
        let path = env::join_paths(env::split_paths(&path).filter(|p| p != &bin))
            .map_err(|_| "无效的 PATH")?;
        cmd.env("PATH", path);
    }
    let original = dir.join("original-bash");
    cmd.env_remove("PXSH_SESSION")
        .env_remove("PXSH_SESSION_DIR")
        .env(
            "SHELL",
            if platform::executable(&original) {
                &original
            } else {
                Path::new("/bin/sh")
            },
        );
    Err(format!("无法启动 ssh: {}", cmd.exec()))
}

// A downstream reader such as head may close the pipe before the CLI has finished.
fn output(msg: fmt::Arguments<'_>) -> Result<(), String> {
    use std::io::Write;
    match io::stdout().lock().write_fmt(msg) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

fn cli(mut args: &[String]) -> Result<i32, String> {
    let mut file = String::new();
    let mut scope = None;
    while let Some((flag, rest)) = args.split_first() {
        match flag.as_str() {
            "-F" => {
                let (path, tail) = rest.split_first().ok_or("请在 -F 后指定配置文件")?;
                let p = std::path::absolute(path).map_err(|e| e.to_string())?;
                if !p.is_file() {
                    return Err(format!("找不到 SSH 配置 {path}"));
                }
                file = p
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "SSH 配置路径需要 UTF-8")?;
                args = tail;
            }
            "--scope" => {
                let (name, tail) = rest.split_first().ok_or("请在 --scope 后指定环境变量名")?;
                if scope.replace(name.as_str()).is_some() {
                    return Err("请只指定一次 --scope".into());
                }
                args = tail;
            }
            _ => break,
        }
    }
    let (cmd, rest) = args
        .split_first()
        .map_or(("enter", &[][..]), |(c, r)| (c.as_str(), r));
    if scope.is_some()
        && matches!(
            cmd,
            "list" | "sessions" | "status" | "switch" | "exec" | "doctor"
        )
    {
        return Err("--scope 仅用于启动会话".into());
    }
    match cmd {
        "--help" | "-h" | "help" => output(format_args!("{VERSION}  ·  {HELP}\n"))?,
        "--version" => output(format_args!("{VERSION}\n"))?,
        "doctor" => return Ok(i32::from(!sys::doctor()?)),
        "list" => output(format_args!("{}", inventory(&Hosts::read(&file)?, false)))?,
        "sessions" => {
            let mut live = false;
            for entry in fs::read_dir(state::runtime_root()?)
                .map_err(|e| e.to_string())?
                .flatten()
            {
                let id = entry.file_name();
                let Some(id) = id.to_str().filter(|s| state::valid_id(s)) else {
                    continue;
                };
                if let Ok(state) = State::load(&entry.path()) {
                    let host = &state.routes[0].current;
                    if state.service {
                        output(format_args!("{id}  {host}  service  {}\n", state.scope))?;
                    } else {
                        output(format_args!("{id}  {host}\n"))?;
                    }
                    live = true;
                }
            }
            if !live {
                output(format_args!("没有活动会话\n"))?;
            }
        }
        "status" => {
            let [id] = rest else {
                return Err("用法 pxsh status SESSION".into());
            };
            let state = State::load(&state::session_dir(id)?)?;
            if !state.service {
                return Err(
                    "仅可查询启用 scope 的无终端服务，交互终端请按 Ctrl+] 输入 status".into(),
                );
            }
            output(format_args!("[pxsh {id}] {}\n", state.describe()))?;
        }
        "switch" => {
            let _signals = sys::Signals::new()?;
            output(format_args!("{}\n", session::switch(rest)?))?;
        }
        "exec" => {
            let [host, script] = rest else {
                return Err("用法 pxsh exec HOST 'COMMAND'".into());
            };
            if script.is_empty() {
                return Err("远端命令不能为空".into());
            }
            let t = Hosts::target(host)?;
            if t == LOCAL {
                return Err("local 是本机保留目标，exec 仅接受 SSH 主机".into());
            }
            return Err(format!(
                "无法启动 ssh: {}",
                ssh(&file, &t, Some((script, false))).exec()
            ));
        }
        "use" | "run" => {
            let (mut path_only, mut follow) = (false, false);
            let mut rest = rest;
            while let Some((flag, tail)) = rest.split_first() {
                match flag.as_str() {
                    "--path" if !path_only => path_only = true,
                    "--follow" if cmd == "run" && !follow => follow = true,
                    _ => break,
                }
                rest = tail;
            }
            if cmd == "use" {
                if env::var_os("PXSH_SESSION_DIR").is_some() {
                    return Err("已在 pxsh 会话中，请按 Ctrl+] 后输入 switch HOST".into());
                }
                let target = match rest {
                    [] => default_host(false)?,
                    [host] => Hosts::target(host)?,
                    _ => return Err("用法 pxsh use [--path] [HOST]".into()),
                };
                return session::run(file, target, Mode::Client(Local::Shell, path_only), scope);
            }
            let usage = "用法 pxsh run [--path] [--follow] HOST -- PROGRAM [ARGS...]";
            let [host, sep, program @ ..] = rest else {
                return Err(usage.into());
            };
            if sep != "--" || program.first().is_none_or(|p| p.is_empty()) {
                return Err(usage.into());
            }
            let target = Hosts::target(host)?;
            let mode = if follow {
                Mode::Follow(program, path_only)
            } else {
                Mode::Client(Local::Program(program), path_only)
            };
            return session::run(file, target, mode, scope);
        }
        _ => {
            let t = match if cmd == "enter" { rest } else { args } {
                [] => default_host(false)?,
                [h] => Hosts::target(h)?,
                _ => return Err("用法 pxsh enter [HOST]".into()),
            };
            return session::run(file, t, Mode::Enter, scope);
        }
    }
    Ok(0)
}

fn utf8(args: Vec<OsString>) -> Result<Vec<String>, String> {
    args.into_iter()
        .map(|s| s.into_string().map_err(|_| "参数需要 UTF-8"))
        .collect::<Result<_, _>>()
        .map_err(String::from)
}

fn start() -> Result<i32, String> {
    let mut argv = env::args_os();
    let name = argv.next().unwrap_or_default();
    let name = Path::new(&name)
        .file_name()
        .and_then(|x| x.to_str())
        .unwrap_or("");
    let args: Vec<_> = argv.collect();
    let login = name.starts_with('-');
    if matches!(name, "bash" | "-bash") {
        return forward(args, login);
    }
    if login || login::shell_invocation(&args) {
        if env::var_os("PXSH_SESSION_DIR").is_some() || env::var_os("PXSH_SESSION").is_some() {
            return forward(args, login);
        }
        login::start(&args, login)
    } else {
        cli(&utf8(args)?)
    }
}

fn main() {
    let code = start().unwrap_or_else(|e| {
        let _ = sys::send(2, format!("pxsh: {e}\n").as_bytes());
        125
    });
    std::process::exit(code);
}
