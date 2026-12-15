use std::ffi::OsString;

#[derive(Clone, Copy)]
pub struct Invocation<'a> {
    pub script: Option<&'a str>,
    positional: &'a [OsString],
}

// Only -c supplies a command string. Never search stdin, scripts or positional
// arguments for control commands. Local Bash may accept additional options.
pub fn parse(args: &[OsString]) -> Result<Invocation<'_>, &'static str> {
    let mut rest = args;
    while let Some((arg, tail)) = rest.split_first() {
        rest = tail;
        let flag = arg.to_str().ok_or("arguments must be UTF-8")?;
        match flag {
            "--noprofile" | "--norc" | "-l" | "--login" | "-i" | "-li" | "-il" => continue,
            "-c" | "-lc" | "-cl" | "-ic" | "-ci" | "-s" => {
                if rest.first().is_some_and(|arg| arg == "--") {
                    rest = &rest[1..];
                }
                if flag == "-s" {
                    break;
                }
                let (script, positional) = rest.split_first().ok_or("-c requires a command")?;
                return Ok(Invocation {
                    script: Some(script.to_str().ok_or("arguments must be UTF-8")?),
                    positional,
                });
            }
            _ => return Err(
                "Bash forwarding supports interactive use, -c, -lc, -l -c and stdin. Local script files cannot be forwarded",
            ),
        }
    }
    Ok(Invocation {
        script: None,
        positional: rest,
    })
}

impl Invocation<'_> {
    pub fn line(self) -> Result<String, &'static str> {
        if self.positional.is_empty() {
            // An empty SSH command opens a shell. An explicit -c '' must
            // never execute a caller's stdin as a script.
            return Ok(match self.script {
                None => String::new(),
                Some("") => "exit 0".into(),
                Some(script) => script.into(),
            });
        }

        // SSH has no separate argv channel. Only calls with positional
        // parameters need a POSIX-compatible shell to reconstruct them.
        let mut line = match self.script {
            Some(script) => {
                let mut line = String::from(r#"exec "$SHELL" -c --"#);
                quote(&mut line, script);
                line
            }
            None => String::from(r#"exec "$SHELL" -s --"#),
        };
        for arg in self.positional {
            quote(&mut line, arg.to_str().ok_or("arguments must be UTF-8")?);
        }
        Ok(line)
    }
}

fn quote(line: &mut String, arg: &str) {
    line.push_str(" '");
    line.push_str(&arg.replace('\'', "'\\''"));
    line.push('\'');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn build(args: &[&str]) -> Result<String, &'static str> {
        parse(&args.iter().map(OsString::from).collect::<Vec<_>>())?.line()
    }

    #[test]
    fn raw_commands_and_shell_requests() {
        let script = "  echo '$HOME' | cat\nexit 42\n";
        for flag in ["-c", "-lc", "-cl", "-ic", "-ci"] {
            assert_eq!(build(&[flag, script]).unwrap(), script);
        }
        assert_eq!(
            build(&["--noprofile", "--norc", "-l", "-c", "--", script]).unwrap(),
            script
        );
        assert_eq!(
            build(&["-lc", "bash -lc 'hostname'"]).unwrap(),
            "bash -lc 'hostname'"
        );
        assert_eq!(build(&["-li"]).unwrap(), "");
        assert_eq!(build(&["-s", "--"]).unwrap(), "");
        assert_eq!(build(&[]).unwrap(), "");
        assert_eq!(build(&["-c", ""]).unwrap(), "exit 0");
        assert!(build(&["-c"]).is_err());
        assert!(build(&["-lc", "--"]).is_err());
        assert!(build(&["local_script.sh"]).is_err());
    }

    #[test]
    fn preserve_argv_and_stdin() {
        let arg = "你好 ' $HOME \" $(uname) \\\nend";
        let line = build(&[
            "-lc",
            "--",
            r#"printf '%s\0' "$0" "$@"; cat; exit 39"#,
            "cli",
            arg,
            "",
            "-i",
        ])
        .unwrap();
        let mut child = Command::new("/bin/sh")
            .env("SHELL", "/bin/sh")
            .args(["-c", &line])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"in\0put").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(39));
        assert_eq!(out.stdout, format!("cli\0{arg}\0\0-i\0in\0put").as_bytes());

        let line = build(&["-s", "--", "a'b"]).unwrap();
        let mut child = Command::new("/bin/sh")
            .env("SHELL", "/bin/sh")
            .args(["-c", &line])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"[ \"$1\" = \"a'b\" ] || exit 1\nexit 37\n")
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(37));
    }
}
