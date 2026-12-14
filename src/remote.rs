use std::io::{self, IsTerminal};

// OpenSSH 将远程命令作为一个字符串交给登录 Shell。只在转发 Bash
// 的 argv 时使用 POSIX 引号；pxsh exec 直接传递用户的命令字符串。
pub fn bash(args: &[String]) -> Result<(String, bool), String> {
    let mut tty = io::stdin().is_terminal() && io::stderr().is_terminal();
    for (i, arg) in args.iter().enumerate() {
        match arg.as_str() {
            "--noprofile" | "--norc" | "-l" | "--login" => {}
            "-i" | "-li" | "-il" => tty = true,
            "-s" => {
                tty = false;
                break;
            }
            "-c" | "-lc" | "-cl" => {
                let rest = &args[i + 1..];
                if rest.is_empty() || rest == ["--"] {
                    return Err("缺少 -c 后的命令".into());
                }
                tty = false;
                break;
            }
            _ => {
                return Err(
                    "仅支持 Bash 交互、-c、-lc、-l -c 和标准输入，不能直接运行本地脚本".into(),
                )
            }
        }
    }
    let mut line = String::from("bash");
    for arg in args {
        line.push_str(" '");
        let mut parts = arg.split('\'');
        line.push_str(parts.next().unwrap_or_default());
        for part in parts {
            line.push_str("'\\''");
            line.push_str(part);
        }
        line.push('\'');
    }
    Ok((line, tty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn build(args: &[&str]) -> Result<(String, bool), String> {
        bash(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    // 模拟 SSH 服务端执行 shell -c，不连接网络。
    fn run(args: &[&str], input: &str) -> i32 {
        let (line, _) = build(args).unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &line])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait().unwrap().code().unwrap()
    }

    #[test]
    fn preserve_argv_and_stdin() {
        let arg = "你好 ' $HOME \" $(uname) \\\nend";
        assert_eq!(
            run(
                &[
                    "-c",
                    r#"[[ $0 == cli && $1 == "$2" && $3 == '' && $4 == -i ]]"#,
                    "cli",
                    arg,
                    arg,
                    "",
                    "-i"
                ],
                ""
            ),
            0
        );
        assert_eq!(
            run(
                &[
                    "-c",
                    "--",
                    r#"read -r line; [[ $line == "$1" ]]"#,
                    "cli",
                    "'$PATH\""
                ],
                "'$PATH\"\n"
            ),
            0
        );
        assert_eq!(run(&["--noprofile", "--norc", "-lc", "exit 39"], ""), 39);
        assert_eq!(run(&["--noprofile", "-l", "-c", "exit 38"], ""), 38);
        assert_eq!(
            run(
                &["-s", "--", "a'b"],
                "[[ $1 == \"a'b\" ]] || exit 1\nexit 37\n"
            ),
            37
        );
        assert_eq!(run(&[], "exit 27\n"), 27);
    }

    #[test]
    fn bash_arguments() {
        assert_eq!(build(&["-li"]).unwrap(), ("bash '-li'".into(), true));
        assert!(!build(&["-c", ":", "-i"]).unwrap().1);
        assert!(build(&["-c"]).is_err());
        assert!(build(&["-lc", "--"]).is_err());
        assert!(build(&["local_script.sh"]).is_err());
    }
}
