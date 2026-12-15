// Only collect literal aliases. OpenSSH evaluates connection settings.
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

pub struct Hosts {
    names: Vec<String>,
    local_alias: bool,
}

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
        let mut names = vec![String::new(); parser.index.len()];
        for (name, i) in parser.index {
            names[i] = name;
        }
        let local_alias = names.iter().any(|s| s == crate::LOCAL);
        names.retain(|s| s != crate::LOCAL);
        Ok(Self { names, local_alias })
    }

    pub fn list(&self) -> &[String] {
        &self.names
    }

    // 旧版允许把 local 作为 SSH 别名，升级后不能静默改为本机执行。
    pub fn check_local(file: &str, target: &str) -> Result<(), String> {
        if target == crate::LOCAL && Self::read(file)?.local_alias {
            return Err(
                "SSH config already defines Host local, rename it before using local mode".into(),
            );
        }
        Ok(())
    }

    pub fn target(name: &str) -> Result<String, String> {
        if !valid(name) {
            return Err("invalid SSH target, use a Host alias or user@host".into());
        }
        Ok(name.into())
    }
}

pub(crate) fn valid(name: &str) -> bool {
    let part = |s: &str| !s.is_empty() && !s.starts_with('-');
    name.bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"._+@:-".contains(&c))
        && match name.split_once('@') {
            Some((user, host)) => part(user) && part(host) && !host.contains('@'),
            None => part(name),
        }
}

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
            let (key, tail) = line.split_at(line.find([' ', '\t', '=']).unwrap_or(line.len()));
            let tail = tail.trim_start_matches([' ', '\t']);
            let value = tail
                .strip_prefix('=')
                .unwrap_or(tail)
                .trim_start_matches([' ', '\t']);

            if key.eq_ignore_ascii_case("Host") {
                for name in words(value).into_iter().filter(|s| valid(s)) {
                    let i = self.index.len();
                    self.index.entry(name).or_insert(i);
                }
            } else if key.eq_ignore_ascii_case("Include") {
                for name in words(value) {
                    self.include(&name, depth)?;
                }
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
        for name in ["dev", "user@mail.example.org", "::1", "user@2001:db8::1"] {
            assert_eq!(Hosts::target(name).unwrap(), name);
        }
        for name in [
            "", "-o", "a@-host", "hi@", "@a", "a@b@c", "a\nb", "name;bad", "a b", "a*bc",
            "x$(cmd)", "/path", "a'b",
        ] {
            assert!(Hosts::target(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn discovery() {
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
            # Host commented-out
            Include "project hosts/*.conf" ~/.ssh/*.extra
            Host "alpha" alias !private *.org test? [a-z] # comment
                # pxsh-cwd ''
                # pxsh-shell unknown
            Host *
            Host beta
            Match all
            Host=alias
        "#,
        )
        .unwrap();
        fs::write(
            inc.join("a.conf"),
            r#"
            hOsT = windows
            Include "${HOME}/.ssh/config"
        "#,
        )
        .unwrap();
        fs::write(inc.join("b.conf"), "Host mac\r\n").unwrap();
        fs::write(ssh.join("site.extra"), "Host alpha\n").unwrap();
        assert_eq!(
            read().unwrap().list(),
            ["windows", "mac", "alpha", "alias", "beta"]
        );
    }
}
