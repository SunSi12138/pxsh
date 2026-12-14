use crate::Target;

#[derive(Default)]
struct Request<'a> {
    login: bool,
    no_profile: bool,
    no_rc: bool,
    command: Option<&'a str>,
    args: &'a [String],
}

impl<'a> Request<'a> {
    fn parse(mut args: &'a [String], interactive: bool) -> Result<Self, String> {
        let mut req = Self::default();
        while let Some((arg, rest)) = args.split_first() {
            args = rest;
            match arg.as_str() {
                "--noprofile" => req.no_profile = true,
                "--norc" => req.no_rc = true,
                "-l" | "--login" => req.login = true,
                "-i" | "-li" | "-il" if interactive => req.login |= arg != "-i",
                "-c" | "-lc" | "-cl" | "-s" if !interactive => {
                    req.login |= arg.len() == 3;
                    if args.first().is_some_and(|s| s == "--") {
                        args = &args[1..];
                    }
                    if arg != "-s" {
                        let (cmd, rest) = args.split_first().ok_or("缺少 -c 后的命令")?;
                        req.command = Some(cmd);
                        args = rest;
                    }
                    req.args = args;
                    break;
                }
                _ => {
                    return Err(
                        "仅支持交互 Shell、-c、-lc、-l -c 和标准输入，不能直接运行本地脚本".into(),
                    )
                }
            }
        }
        Ok(req)
    }
}

// OpenSSH 将整条命令交给远端登录 Shell 解析，必须逐参数引用。
fn quote(out: &mut String, value: &str) {
    out.push('\'');
    let mut parts = value.split('\'');
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        out.push_str("'\\''");
        out.push_str(part);
    }
    out.push('\'');
}

// Windows 原生 argv：引号前及末尾的反斜杠需要加倍。
fn windows_arg(out: &mut String, value: &str) {
    out.push('"');
    let mut slashes = 0;
    for c in value.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        if c == '"' {
            slashes = slashes * 2 + 1;
        }
        for _ in 0..slashes {
            out.push('\\');
        }
        out.push(c);
        slashes = 0;
    }
    for _ in 0..slashes * 2 {
        out.push('\\');
    }
    out.push('"');
}

fn posix(t: &Target, req: &Request<'_>, interactive: bool) -> Result<String, String> {
    let zsh = t.shell == "zsh";
    let shell = if zsh { "zsh" } else { "bash" };
    let windows = matches!(t.shell.as_str(), "wsl" | "git-bash");
    let cmd_len = req.command.map_or(0, str::len);
    let mut line = String::with_capacity(64 + t.cwd.len() + cmd_len);
    if !windows {
        line.push_str("exec");
    }
    let mut push = |arg: &str| {
        if !line.is_empty() {
            line.push(' ');
        }
        if windows {
            windows_arg(&mut line, arg);
        } else {
            quote(&mut line, arg);
        }
    };
    match t.shell.as_str() {
        "git-bash" => {} // 由 ProcessStartInfo.FileName 指定可执行文件。
        "wsl" => {
            push("--exec");
            push(shell);
        }
        _ => push(shell),
    }
    let mut cd = String::new();
    if !t.cwd.is_empty() {
        if !t.cwd.starts_with('/') {
            return Err("Bash/Zsh 目录必须为远端绝对路径".into());
        }
        cd.reserve(40 + t.cwd.len() + cmd_len);
        cd.push_str("builtin cd -- ");
        quote(&mut cd, &t.cwd);
        cd.push_str(" || exit 72\n");
        if req.command.is_none() {
            // 外层 Shell 只负责 cd，内层 Shell 原样接管 stdin 和终端。
            cd.push_str("exec \"$@\"");
            push("-c");
            push(&cd);
            push("pxsh");
            push(shell);
        }
    }
    if zsh {
        if req.no_profile || req.no_rc {
            push("-f");
        }
    } else {
        if req.no_profile {
            push("--noprofile");
        }
        if req.no_rc {
            push("--norc");
        }
    }
    if req.login {
        push("-l");
    }
    if let Some(cmd) = req.command {
        push("-c");
        push("--");
        if cd.is_empty() {
            push(cmd);
        } else {
            cd.push_str(cmd);
            push(&cd);
        }
    } else if interactive {
        push("-i");
    } else {
        push("-s");
        push("--");
    }
    for arg in req.args {
        push(arg);
    }
    Ok(line)
}

fn base64(out: &mut String, bytes: impl Iterator<Item = u8>) {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut value = 0u16;
    let mut bits = 0;
    for byte in bytes {
        value = (value << 8) | u16::from(byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(TABLE[((value >> bits) & 63) as usize] as char);
        }
    }
    if bits != 0 {
        out.push(TABLE[((value << (6 - bits)) & 63) as usize] as char);
        out.push_str(if bits == 2 { "==" } else { "=" });
    }
}

// 用户数据独立编码为 UTF-8，PowerShell 启动脚本本身只有 ASCII。
fn ps_string(script: &mut String, value: &str) {
    script.push_str("([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('");
    base64(script, value.bytes());
    script.push_str("')))");
}

fn windows(t: &Target, req: &Request<'_>, interactive: bool) -> Result<String, String> {
    let mut line = String::from(if t.shell == "pwsh" {
        "pwsh.exe -NoLogo"
    } else {
        "powershell.exe -NoLogo"
    });
    let mut script = String::new();
    if matches!(t.shell.as_str(), "git-bash" | "wsl") {
        // 进程直接继承标准流，避免 PowerShell 对管道数据转码。
        line.push_str(" -NoProfile");
        script.push_str("$ErrorActionPreference='Stop'\n$s=[Diagnostics.ProcessStartInfo]::new()\n$s.UseShellExecute=$false\n");
        script.push_str(if t.shell == "wsl" {
            "$s.FileName='wsl.exe'\n"
        } else {
            "$s.FileName=$env:ProgramFiles+'\\Git\\bin\\bash.exe'\n"
        });
        script.push_str("$s.Arguments=");
        ps_string(&mut script, &posix(t, req, interactive)?);
        script
            .push_str("\n$p=[Diagnostics.Process]::Start($s)\n$p.WaitForExit()\nexit $p.ExitCode");
    } else {
        if !interactive && (req.command.is_none() || !req.args.is_empty()) {
            return Err("PowerShell 仅接受 -c 或 -lc 命令文本，不支持 Bash 位置参数或 -s".into());
        }
        if req.no_rc || req.no_profile || (!interactive && !req.login) {
            line.push_str(" -NoProfile");
        }
        if interactive && t.cwd.is_empty() {
            return Ok(line);
        }
        line.push_str(if interactive {
            " -NoExit"
        } else {
            " -NonInteractive"
        });
        if !t.cwd.is_empty() {
            script.push_str("try {Set-Location -LiteralPath ");
            ps_string(&mut script, &t.cwd);
            script.push_str(" -ErrorAction Stop} catch {Write-Error $_\nexit 72}\n");
        }
        if let Some(cmd) = req.command {
            script.push_str("& ([ScriptBlock]::Create(");
            ps_string(&mut script, cmd);
            script
                .push_str("))\nif ($?) {exit 0}\nif ($LASTEXITCODE) {exit $LASTEXITCODE}\nexit 1");
        }
    }
    line.push_str(" -OutputFormat Text -EncodedCommand ");
    // 编码前按 UTF-16LE 和 Base64 的实际长度校验 cmd.exe 上限。
    let size = (script.len() * 2).div_ceil(3) * 4;
    if line.len() + size > 8100 {
        return Err("远程 Windows 命令超出 cmd.exe 长度限制，请拆分执行".into());
    }
    line.reserve(size);
    base64(&mut line, script.bytes().flat_map(|b| [b, 0]));
    Ok(line)
}

fn build(t: &Target, req: &Request<'_>, interactive: bool) -> Result<String, String> {
    match t.shell.as_str() {
        "auto" | "bash" | "zsh" => posix(t, req, interactive),
        "git-bash" | "wsl" | "powershell" | "pwsh" => windows(t, req, interactive),
        _ => Err("未知远程 Shell，请使用 auto/bash/zsh/git-bash/wsl/powershell/pwsh".into()),
    }
}

pub fn command(t: &Target, args: &[String], interactive: bool) -> Result<String, String> {
    if interactive && t.shell == "auto" && t.cwd.is_empty() && args.is_empty() {
        return Ok(String::new());
    }
    build(t, &Request::parse(args, interactive)?, interactive)
}

pub fn probe(t: &Target) -> Result<String, String> {
    build(
        t,
        &Request {
            command: Some("exit 0"),
            ..Request::default()
        },
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn target(shell: &str) -> Target {
        Target {
            host: "dev".into(),
            shell: shell.into(),
            cwd: String::new(),
        }
    }

    fn build_line(t: &Target, args: &[&str]) -> Result<String, String> {
        command(
            t,
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            false,
        )
    }

    // 模拟 SSH 服务端执行 shell -c，不连接网络。
    fn run(t: &Target, args: &[&str], input: &str) -> i32 {
        let mut child = Command::new("/bin/sh")
            .args(["-c", &build_line(t, args).unwrap()])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap().status.code().unwrap()
    }

    #[test]
    fn posix_preserves_arguments_stdin_and_cwd() {
        let dir = std::env::current_dir()
            .unwrap()
            .join(format!("test-{} 你好 ' $HOME $(uname)", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for shell in ["bash", "zsh"] {
            if shell == "zsh" && !std::path::Path::new("/usr/bin/zsh").exists() {
                continue;
            }
            let mut t = target(shell);
            t.cwd = dir.to_str().unwrap().to_string();
            assert_eq!(
                run(
                    &t,
                    &[
                        "-c",
                        r#"[[ $PWD == "$1" && $0 == abc && $2 == '' ]]"#,
                        "abc",
                        &t.cwd,
                        ""
                    ],
                    ""
                ),
                0
            );
            assert_eq!(
                run(
                    &t,
                    &[
                        "-c",
                        r#"read -r line; [[ $line == "$1" ]]"#,
                        "r",
                        "'$PATH\""
                    ],
                    "'$PATH\"\n"
                ),
                0
            );
            assert_eq!(
                run(&t, &["--noprofile", "--norc", "-lc", "exit 39"], ""),
                39
            );
            assert_eq!(
                run(&t, &["--noprofile", "--norc", "-l", "-c", "exit 38"], ""),
                38
            );
            assert_eq!(
                run(
                    &t,
                    &["-s", "--", &t.cwd],
                    "[[ $1 == \"$PWD\" ]] || exit 1\nexit 37\n"
                ),
                37
            );
            assert_eq!(run(&t, &[], "exit 27\n"), 27);
            t.cwd.push_str("/does-not-exist");
            assert_eq!(run(&t, &["-c", "true; exit 0"], ""), 72);
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn shell_and_argument_validation() {
        assert_eq!(command(&target("auto"), &[], true).unwrap(), "");
        assert_eq!(
            command(&target("bash"), &["-li".into()], true).unwrap(),
            "exec 'bash' '-l' '-i'"
        );
        assert!(build_line(&target("invalid"), &["-c", "true"]).is_err());
        assert!(build_line(&target("bash"), &["-c"]).is_err());
        assert!(build_line(&target("bash"), &["local_script.sh"]).is_err());
        assert!(build_line(&target("powershell"), &["-c", "pwd", "arg"]).is_err());
        assert!(build_line(&target("pwsh"), &["-s"]).is_err());
        assert!(build_line(&target("pwsh"), &["-c", &"a".repeat(9000)]).is_err());
    }

    #[test]
    fn windows_quoting_and_encoding() {
        for (value, expected) in [
            ("", ""),
            ("a", "YQ=="),
            ("hello", "aGVsbG8="),
            ("你好", "5L2g5aW9"),
        ] {
            let mut out = String::new();
            base64(&mut out, value.bytes());
            assert_eq!(out, expected);
        }
        for (value, expected) in [
            ("", "\"\""),
            ("a b\\", "\"a b\\\\\""),
            ("a\"b", "\"a\\\"b\""),
        ] {
            let mut out = String::new();
            windows_arg(&mut out, value);
            assert_eq!(out, expected);
        }
        for shell in ["powershell", "pwsh", "git-bash", "wsl"] {
            let mut t = target(shell);
            t.cwd = "/d/project".into();
            for line in [
                build_line(&t, &["-c", "'$HOME'; $(hello) 你好"]).unwrap(),
                command(&t, &[], true).unwrap(),
                probe(&t).unwrap(),
            ] {
                let (_, encoded) = line.split_once(" -EncodedCommand ").unwrap();
                assert!(encoded.len() % 4 == 0 && !encoded.is_empty());
                assert!(encoded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)));
            }
        }
    }
}
