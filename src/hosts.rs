// Only collect literal aliases and local hints. OpenSSH evaluates connection settings.
use crate::Target;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

pub struct Hosts(Vec<Target>);

impl Hosts {
    pub fn read(path: &str) -> Result<Self, String> {
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty());
        Self::load(Path::new(path), home.as_deref().map(Path::new))
    }

    fn load(path: &Path, home: Option<&Path>) -> Result<Self, String> {
        let mut parser = Parser {
            home,
            ..Parser::default()
        };
        if !path.as_os_str().is_empty() {
            parser.read(path, 0)?;
        } else if let Some(home) = home {
            parser.read(&home.join(".ssh/config"), 0)?;
        }
        // Keep declaration order and discard the index after parsing.
        for (name, i) in parser.index {
            let t = &mut parser.targets[i];
            t.host = name;
            if t.shell.is_empty() {
                t.shell.push_str("auto");
            }
        }
        Ok(Self(parser.targets))
    }

    pub fn list(&self) -> &[Target] {
        &self.0
    }

    pub fn get(&self, name: &str) -> Result<Target, String> {
        if !valid(name) {
            return Err("无效的 SSH 目标，请使用 Host 别名或 user@host".into());
        }
        let find = |s: &str| self.0.iter().find(|t| t.host == s);
        let hint = find(name).or_else(|| name.split_once('@').and_then(|(_, host)| find(host)));
        Ok(Target {
            host: name.into(),
            shell: hint.map_or("auto", |t| t.shell.as_str()).into(),
            cwd: hint.map(|t| t.cwd.clone()).unwrap_or_default(),
        })
    }
}

fn valid(name: &str) -> bool {
    let part = |s: &str| !s.is_empty() && !s.starts_with('-');
    name.bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"._+@:-".contains(&c))
        && match name.split_once('@') {
            Some((user, host)) => part(user) && part(host) && !host.contains('@'),
            None => part(name),
        }
}

// Only Host and Include take a list. Leave backslashes in Windows cwd hints alone.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.push(chars.next().unwrap_or(c)),
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => word.push(c),
            '"' | '\'' => quote = Some(c),
            '#' if word.is_empty() => break,
            ' ' | '\t' => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if quote.is_none() && !word.is_empty() {
        out.push(word);
    }
    out
}

fn expand(path: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(pattern) = CString::new(path.as_os_str().as_bytes()) else {
        return paths;
    };
    // SAFETY: glob initializes the zeroed descriptor. On success gl_pathv has
    // gl_pathc valid C strings. Copy each before releasing the descriptor once.
    unsafe {
        let mut matches: libc::glob_t = std::mem::zeroed();
        if libc::glob(pattern.as_ptr(), 0, None, &mut matches) == 0 {
            for i in 0..matches.gl_pathc {
                let name = CStr::from_ptr(*matches.gl_pathv.add(i));
                paths.push(PathBuf::from(OsStr::from_bytes(name.to_bytes())));
            }
        }
        libc::globfree(&mut matches);
    }
    paths
}

#[derive(Default)]
struct Parser<'a> {
    home: Option<&'a Path>,
    seen: HashSet<(u64, u64)>,
    index: HashMap<String, usize>,
    targets: Vec<Target>,
}

impl Parser<'_> {
    fn include(&mut self, name: &str, depth: u8) -> Result<(), String> {
        let pattern = if name.starts_with('/') {
            PathBuf::from(name)
        } else if let Some(home) = self.home {
            if let Some(rest) = name
                .strip_prefix("~/")
                .or_else(|| name.strip_prefix("${HOME}/"))
            {
                home.join(rest.trim_start_matches('/'))
            } else {
                home.join(".ssh").join(name)
            }
        } else {
            return Ok(());
        };
        for path in expand(&pattern) {
            self.read(&path, depth + 1)?;
        }
        Ok(())
    }

    fn read(&mut self, path: &Path, depth: u8) -> Result<(), String> {
        let Ok(meta) = fs::metadata(path) else {
            return Ok(());
        };
        if depth > 16 || !meta.is_file() || !self.seen.insert((meta.dev(), meta.ino())) {
            return Ok(());
        }
        let Ok(file) = File::open(path) else {
            return Ok(());
        };
        let mut reader = BufReader::new(file);
        let mut active = Vec::new();
        let mut buf = String::new();
        loop {
            buf.clear();
            if reader
                .read_line(&mut buf)
                .map_err(|e| format!("{}: {e}", path.display()))?
                == 0
            {
                break;
            }
            let line = buf.trim_matches([' ', '\t', '\n', '\r']);
            let comment = line.strip_prefix('#');
            let line = comment.unwrap_or(line).trim_start_matches([' ', '\t']);
            let (key, tail) = line.split_at(line.find([' ', '\t', '=']).unwrap_or(line.len()));
            let tail = tail.trim_start_matches([' ', '\t']);
            let value = tail
                .strip_prefix('=')
                .unwrap_or(tail)
                .trim_start_matches([' ', '\t']);

            if comment.is_some() {
                if !active.is_empty() {
                    self.hint(&active, key, value)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                }
            } else if key.eq_ignore_ascii_case("Host") {
                active.clear();
                for name in words(value).into_iter().filter(|s| valid(s)) {
                    let id = self.index.entry(name).or_insert_with(|| {
                        self.targets.push(Target::default());
                        self.targets.len() - 1
                    });
                    active.push(*id);
                }
            } else if key.eq_ignore_ascii_case("Match") {
                active.clear();
            } else if key.eq_ignore_ascii_case("Include") {
                for name in words(value) {
                    self.include(&name, depth)?;
                }
            }
        }
        Ok(())
    }

    fn hint(&mut self, active: &[usize], key: &str, value: &str) -> Result<(), &'static str> {
        let shell =
            key.eq_ignore_ascii_case("pxsh-shell") || key.eq_ignore_ascii_case("renv-shell");
        if !shell && !key.eq_ignore_ascii_case("pxsh-cwd") && !key.eq_ignore_ascii_case("renv-cwd")
        {
            return Ok(());
        }
        let value = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(value);
        if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
            return Err(if shell {
                "无效的 pxsh-shell"
            } else {
                "无效的 pxsh-cwd"
            });
        }
        if shell
            && !matches!(
                value,
                "auto" | "bash" | "zsh" | "powershell" | "pwsh" | "git-bash" | "wsl"
            )
        {
            return Err("不支持的 pxsh-shell");
        }
        for &i in active {
            let t = &mut self.targets[i];
            let dest = if shell { &mut t.shell } else { &mut t.cwd };
            if dest.is_empty() {
                dest.push_str(value);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn explicit_targets() {
        let hosts = Hosts(Vec::new());
        for name in ["dev", "user@mail.example.org", "::1", "user@2001:db8::1"] {
            let t = hosts.get(name).unwrap();
            assert_eq!(t.host, name);
            assert_eq!(t.shell, "auto");
        }
        for name in [
            "", "-o", "a@-host", "hi@", "@a", "a@b@c", "a\nb", "name;bad", "a b", "a*bc",
            "x$(cmd)", "/path", "a'b",
        ] {
            assert!(hosts.get(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn discovery_and_hints() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let home = std::env::temp_dir().join(format!("pxsh-hosts-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        let _cleanup = Cleanup(home.clone());
        let ssh = home.join(".ssh");
        let inc = ssh.join("project hosts");
        fs::create_dir_all(&inc).unwrap();
        let config = ssh.join("config");
        let read = || Hosts::load(Path::new(""), Some(&home));
        assert!(read().unwrap().list().is_empty());

        fs::write(
            &config,
            r#"
            # pxsh-shell zsh
            Include "project hosts/*.conf" ~/.ssh/*.extra
            Host "alpha" alias !private *.org test? [a-z] # comment
                # pxsh-shell bash
                # pxsh-cwd /srv/项目 A
            Host *
                # pxsh-shell pwsh
            Host beta
            Match all
                # pxsh-cwd /not-a-default
            Host=alias
                # pxsh-shell pwsh
        "#,
        )
        .unwrap();
        fs::write(
            inc.join("a.conf"),
            r#"
            hOsT = windows
                # pxsh-shell git-bash
                # pxsh-cwd "D:\My Project"
            Include "${HOME}/.ssh/config"
        "#,
        )
        .unwrap();
        fs::write(inc.join("b.conf"), "Host mac\r\n  # pxsh-shell zsh\r\n").unwrap();
        fs::write(ssh.join("site.extra"), "Host alpha\n  # renv-shell wsl\n").unwrap();
        let hosts = read().unwrap();
        let all = hosts.list();
        assert_eq!(
            all.iter().map(|t| t.host.as_str()).collect::<Vec<_>>(),
            ["windows", "mac", "alpha", "alias", "beta"]
        );
        let windows = hosts.get("alice@windows").unwrap();
        assert_eq!(windows.host, "alice@windows");
        assert_eq!(windows.shell, "git-bash");
        assert_eq!(windows.cwd, r"D:\My Project");
        assert_eq!(all[1].shell, "zsh");
        assert_eq!(all[2].shell, "wsl");
        assert_eq!(all[3].shell, "bash");
        assert_eq!(all[3].cwd, "/srv/项目 A");
        assert_eq!(all[4].shell, "auto");
        assert!(all[4].cwd.is_empty());

        for hint in ["pxsh-shell bad", "pxsh-cwd /home/a\x07", "renv-shell ''"] {
            fs::write(&config, format!("Host server\n  # {hint}\n")).unwrap();
            assert!(read().is_err());
        }
        fs::write(
            &config,
            "Host server\n# renv-shell=wsl\n# renv-cwd /mnt/d/test\n",
        )
        .unwrap();
        let legacy = Hosts::read(config.to_str().unwrap())
            .unwrap()
            .get("server")
            .unwrap();
        assert_eq!(legacy.shell, "wsl");
        assert_eq!(legacy.cwd, "/mnt/d/test");
    }
}
