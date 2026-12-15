mod adapter;
mod hosts;
mod input;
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
    fmt,
    io::{self, IsTerminal},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

const VERSION: &str = concat!("pxsh ", env!("CARGO_PKG_VERSION"));
const LOCAL: &str = "local";
const HELP: &str = r#"SSH terminals and per-session Bash forwarding on Linux

  pxsh [HOST]                        Open a terminal (default: local)
  pxsh run HOST [PROGRAM [ARGS...]]  Start a local program or shell, forward Bash to HOST
  pxsh exec [-t|-T] HOST 'COMMAND'   Run one command over SSH
  pxsh list                          List local and configured SSH hosts
  pxsh status                        List targets and mark the current scope
  pxsh switch HOST                   Switch the caller's target (- for previous)
  pxsh switch @N HOST                Switch assignment N (@0 is the default)
  pxsh switch --id VALUE HOST        Assign a target by scope value
  pxsh forget @N | --id VALUE        Remove a scope assignment and its history
  pxsh [-F FILE] doctor              Check local requirements and strict SSH config
  pxsh --login                       Start a login shell
  pxsh --version                     Print the version

Options before the command or between run and HOST:
  -F FILE         Use this OpenSSH configuration
  --scope NAME    Separate Bash targets by environment variable
  --adapter FILE  Read JSON Lines from a local executable (requires --scope)
  --path          Forward via PATH and SHELL only (run, absolute paths stay local)
  --follow        Wait for background descendants (run with a program, no prompt)

The remote account's default shell interprets forwarded commands and exec.
Name another shell in the command if needed.
Both request a remote PTY when all three streams are terminals.
Use exec -t to force a PTY or exec -T to disable it.

In an interactive session, type pxsh switch, pxsh status or pxsh help at line start.
A leading space passes the line to the foreground program.
In managed Bash calls, run pxsh switch, forget, status or list as a standalone command.
Direct file operations by local programs stay local. See pxsh(1) for details."#;

fn ssh(file: &str, host: &str, request: Option<(&str, bool)>) -> Result<Command, String> {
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
        ssh.args([if tty { "-tt" } else { "-T" }, "--", host]);
        // A managed shell request keeps the same PTY and batch settings.
        if !command.is_empty() {
            ssh.arg(command);
        }
    } else {
        // Let OpenSSH handle RemoteCommand and RequestTTY for direct terminals.
        ssh.args(["--", host]);
    }
    // OpenSSH also invokes local helpers for connection probes. Never
    // forward a ProxyCommand through the host we are switching away from.
    if let Some(dir) = env::var_os("PXSH_SESSION_DIR").map(PathBuf::from) {
        if let Some(path) = env::var_os("PATH") {
            let bin = dir.join("bin");
            let path = env::join_paths(env::split_paths(&path).filter(|p| p != &bin))
                .map_err(|_| "invalid PATH")?;
            ssh.env("PATH", path);
        }
        let original = dir.join("original-bash");
        ssh.env_remove("PXSH_SESSION_DIR").env(
            "SHELL",
            if platform::executable(&original) {
                &original
            } else {
                Path::new("/bin/sh")
            },
        );
    }
    ssh.env_remove("PXSH_CONTROL_DIR");
    Ok(ssh)
}

fn inventory(hosts: &Hosts, numbered: bool) -> String {
    use fmt::Write;
    let mut text = String::from(if numbered {
        "0) local  (this machine)\n"
    } else {
        "local  (this machine)\n"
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
        return Err("no target selected".into());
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
        .ok_or_else(|| "invalid selection".into())
}
fn default_host(login: bool) -> Result<String, String> {
    if let Some(s) = env::var_os("PXSH_DEFAULT").filter(|s| !s.is_empty()) {
        return Hosts::target(s.to_str().ok_or("PXSH_DEFAULT must be UTF-8")?);
    }
    // 不能让没有明确目标的管道命令因交互默认值变化而在本机运行。
    if !io::stdin().is_terminal() {
        return Err("specify a host or set PXSH_DEFAULT".into());
    }
    if login && Hosts::read("")?.list().iter().any(|h| h == "pxsh-default") {
        return Ok("pxsh-default".into());
    }
    Ok(LOCAL.into())
}

// Recognize only a complete, literal management command. Anything requiring
// shell evaluation must stay on the selected host, including pipelines.
fn management(script: &str) -> Option<Vec<String>> {
    let script = script.trim_matches([' ', '\t', '\n']);
    let rest = script.strip_prefix("pxsh")?.strip_prefix([' ', '\t'])?;
    let words = rest.split_ascii_whitespace();
    if !matches!(
        words.clone().next()?,
        "switch" | "forget" | "status" | "list" | "help" | "-h" | "--help" | "--version"
    ) {
        return None;
    }
    // Permit UTF-8 scope IDs. Bash syntax uses ASCII metacharacters.
    rest.bytes()
        .all(|b| !b.is_ascii() || b.is_ascii_alphanumeric() || b" \t._+@:-/=".contains(&b))
        .then(|| words.map(str::to_owned).collect())
}

fn forward(args: Vec<OsString>, login: bool) -> Result<i32, String> {
    let dir = env::var_os("PXSH_SESSION_DIR")
        .map(PathBuf::from)
        .ok_or("no active session, refusing to run locally")?;
    let call = remote::parse(&args);
    let control = call.ok().and_then(|call| call.script).and_then(management);
    // Forget must work even at capacity and must not register the caller.
    if let Some(words) = &control {
        if words[0] == "forget" {
            return cli(words, String::new());
        }
    }
    let (file, target) = State::destination(&dir)?;
    if let Some(words) = control {
        return cli(&words, file);
    }
    if target == LOCAL {
        let mut bash = platform::native_bash(Some(&dir), login)?;
        return Err(format!(
            "cannot start local Bash: {}",
            bash.args(args).exec()
        ));
    }
    let line = call?.line()?;
    let mut cmd = ssh(&file, &target, Some((&line, sys::interactive())))?;
    Err(format!("cannot start ssh: {}", cmd.exec()))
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

fn cli(mut args: &[String], mut file: String) -> Result<i32, String> {
    let mut scope = None;
    let mut adapter = None;
    let (mut run, mut path_only, mut follow) = (false, false, false);
    while let Some((flag, rest)) = args.split_first() {
        args = match flag.as_str() {
            "run" if !run => {
                run = true;
                rest
            }
            "-F" => {
                let (path, tail) = rest.split_first().ok_or("-F requires a file")?;
                if !file.is_empty() {
                    return Err("specify -F only once".into());
                }
                let p = std::path::absolute(path).map_err(|e| e.to_string())?;
                if !p.is_file() {
                    return Err(format!("SSH config not found: {path}"));
                }
                file = p
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "SSH config path must be UTF-8")?;
                tail
            }
            "--scope" => {
                let (name, tail) = rest
                    .split_first()
                    .ok_or("--scope requires an environment variable name")?;
                if scope.replace(name.as_str()).is_some() {
                    return Err("specify --scope only once".into());
                }
                tail
            }
            "--adapter" => {
                let (path, tail) = rest
                    .split_first()
                    .ok_or("--adapter requires an executable path")?;
                let path = std::path::absolute(path).map_err(|e| e.to_string())?;
                if !platform::executable(&path) {
                    return Err(format!("adapter is not executable: {}", path.display()));
                }
                if adapter.replace(path).is_some() {
                    return Err("specify --adapter only once".into());
                }
                tail
            }
            "--path" if !path_only => {
                path_only = true;
                rest
            }
            "--follow" if !follow => {
                follow = true;
                rest
            }
            _ => break,
        };
    }

    if adapter.is_some() && matches!(scope, None | Some("off")) {
        return Err("--adapter requires --scope NAME".into());
    }
    if run {
        let usage = "usage: pxsh run HOST [PROGRAM [ARGS...]]";
        let [host, program @ ..] = args else {
            return Err(usage.into());
        };
        let target = Hosts::target(host)?;
        let mode = match program {
            [] if follow => return Err("--follow requires a program".into()),
            [] if env::var_os("PXSH_SESSION_DIR").is_some() => {
                return Err("already in pxsh, use pxsh switch HOST".into());
            }
            [] => Mode::Client(Local::Shell, path_only),
            [p, ..] if p.is_empty() || p.starts_with('-') => return Err(usage.into()),
            _ if follow => Mode::Follow(program, path_only),
            _ => Mode::Client(Local::Program(program), path_only),
        };
        return session::run(file, target, mode, scope, adapter.as_deref());
    }
    if path_only || follow {
        return Err("--path and --follow require run".into());
    }
    let (cmd, rest) = args
        .split_first()
        .map_or(("", &[][..]), |(c, r)| (c.as_str(), r));
    if scope.is_some()
        && matches!(
            cmd,
            "list" | "status" | "switch" | "forget" | "exec" | "doctor"
        )
    {
        return Err("--scope requires a new session".into());
    }
    match cmd {
        "--help" | "-h" | "help" if rest.is_empty() => {
            output(format_args!("{VERSION}  ·  {HELP}\n"))?
        }
        "--version" if rest.is_empty() => output(format_args!("{VERSION}\n"))?,
        "doctor" if rest.is_empty() => return Ok(i32::from(!sys::doctor(&file)?)),
        "list" if rest.is_empty() => {
            output(format_args!("{}", inventory(&Hosts::read(&file)?, false)))?
        }
        "enter" | "use" | "sessions" | "scopes" => {
            return Err(format!("unknown command {cmd}, see pxsh --help"));
        }
        "status" => {
            if !rest.is_empty() {
                return Err("usage: pxsh status".into());
            }
            let selected = state::select()?;
            let state = State::load(&selected.dir)?;
            if !selected.current && !state.service {
                return Err("the background service has stopped".into());
            }
            if state.scope.is_empty() {
                output(format_args!("{}\n", state.routes[0].current))?;
            } else {
                output(format_args!(
                    "{}\n",
                    state.describe(Some(state.current_id()?))
                ))?;
            }
        }
        "forget" => output(format_args!("{}\n", session::forget_selected(rest)?))?,
        "switch" => {
            let _signals = sys::Signals::new()?;
            output(format_args!("{}\n", session::switch(rest)?))?;
        }
        "exec" => {
            let (host, script, tty) = match rest {
                [host, script] => (host, script, sys::interactive()),
                [flag, host, script] if flag == "-t" || flag == "-T" => {
                    (host, script, flag == "-t")
                }
                _ => return Err("usage: pxsh exec [-t|-T] HOST 'COMMAND'".into()),
            };
            if script.is_empty() {
                return Err("remote command cannot be empty".into());
            }
            let t = Hosts::target(host)?;
            if t == LOCAL {
                return Err("exec requires an SSH host, local is reserved".into());
            }
            return Err(format!(
                "cannot start ssh: {}",
                ssh(&file, &t, Some((script, tty)))?.exec()
            ));
        }
        _ => {
            let t = match args {
                [] => default_host(false)?,
                [h] => Hosts::target(h)?,
                _ => return Err("usage: pxsh [HOST]".into()),
            };
            return session::run(file, t, Mode::Enter, scope, adapter.as_deref());
        }
    }
    Ok(0)
}

fn utf8(args: Vec<OsString>) -> Result<Vec<String>, String> {
    args.into_iter()
        .map(|s| s.into_string().map_err(|_| "arguments must be UTF-8"))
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
        if env::var_os("PXSH_SESSION_DIR").is_some() {
            return forward(args, login);
        }
        login::start(&args, login)
    } else {
        cli(&utf8(args)?, String::new())
    }
}

fn main() {
    let code = start().unwrap_or_else(|e| {
        let _ = sys::send(2, format!("pxsh: {e}\n").as_bytes());
        125
    });
    std::process::exit(code);
}
