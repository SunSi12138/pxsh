use std::ffi::OsString;

// Only -c supplies a command string. Never search stdin, scripts or positional
// arguments for control commands. Local Bash may accept additional options.
pub fn command(args: &[OsString]) -> Result<Option<&str>, &'static str> {
    for (i, arg) in args.iter().enumerate() {
        match arg.to_str().ok_or("arguments must be UTF-8")? {
            "--noprofile" | "--norc" | "-l" | "--login" | "-i" | "-li" | "-il" => {}
            "-s" => break,
            "-c" | "-lc" | "-cl" | "-ic" | "-ci" => {
                let rest = &args[i + 1..];
                let offset = usize::from(rest.first().is_some_and(|s| s == "--"));
                let script = rest.get(offset).ok_or("-c requires a command")?;
                return Ok(script.to_str());
            }
            _ => {
                return Err(
                    "Bash forwarding supports interactive use, -c, -lc, -l -c and stdin. Local script files cannot be forwarded",
                )
            }
        }
    }
    Ok(None)
}

// OpenSSH passes a single string to the login shell. Quote each Bash argument.
pub fn bash(args: &[String]) -> String {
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
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn build(args: &[&str]) -> Result<String, String> {
        command(&args.iter().map(OsString::from).collect::<Vec<_>>())?;
        Ok(bash(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        ))
    }

    // 模拟 SSH 服务端执行 shell -c，不连接网络。
    fn run(args: &[&str], input: &str) -> i32 {
        let line = build(args).unwrap();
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
        assert_eq!(build(&["-li"]).unwrap(), "bash '-li'");
        assert_eq!(build(&["-c", ":", "-i"]).unwrap(), "bash '-c' ':' '-i'");
        assert_eq!(build(&["-ic", ":"]).unwrap(), "bash '-ic' ':'");
        assert!(build(&["-c"]).is_err());
        assert!(build(&["-lc", "--"]).is_err());
        assert!(build(&["local_script.sh"]).is_err());
    }
}
