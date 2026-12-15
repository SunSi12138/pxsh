# pxsh

[简体中文](README.zh-CN.md) · [Manual](man/pxsh.1) · [Releases](https://github.com/SunSi12138/pxsh/releases)

Keep a CLI running on Linux and choose where its Bash calls execute. Each terminal has its own target. You can also assign a different SSH host to each conversation in a shared service. Only the Linux client needs pxsh.

```sh
pxsh run linux-a
```

In the local shell, type `hostname` to see the client's name and `bash -c hostname` for the remote name. On a fresh line, type **`pxsh switch linux-b`** and press Enter. The next Bash call goes to `linux-b`. Type **`pxsh status`** to check. Running commands stay where they started.

| Command | What runs where |
| --- | --- |
| `pxsh` | Open a terminal on the default target, initially `local`. |
| `pxsh linux-a` | Open an SSH terminal. The remote shell handles ordinary input. |
| `pxsh exec linux-a 'hostname'` | Run one command through SSH and return its exit status. |
| `pxsh run linux-a` | Open a local Bash that forwards subsequent Bash invocations to `linux-a`. |
| `pxsh run linux-a PROGRAM [ARGS...]` | Start a local program with the same forwarding. |
| `pxsh run local PROGRAM` | Start locally and switch to SSH later. |
| `pxsh list` / `pxsh status` | List configured hosts or show the active target and conversation assignments. |

For a local CLI, try `pxsh run linux-a codex --no-daemon`. pxsh cannot adopt an already running service. Direct file access, built-in editing tools and programs launched without Bash can still run locally. pxsh provides no file isolation.

## Install

The [release workflow](.github/workflows/release.yml) builds portable `.tar.gz`, Debian `.deb` and RPM `.rpm` packages for Linux x86-64 and ARM64. Use these project builds until official distribution packages are available. Installation leaves your login shell unchanged.

Choose an asset matching the client architecture from [Releases](https://github.com/SunSi12138/pxsh/releases) and download the same release's `SHA256SUMS`. In a directory containing only those two files, run `sha256sum --ignore-missing -c SHA256SUMS`. To verify build provenance with GitHub CLI, replace `FILENAME` in `gh attestation verify FILENAME --repo SunSi12138/pxsh`.

Install a verified package with your package manager. For Arch Linux, the release workflow generates a source `PKGBUILD` with the version and SHA-256 checksum filled in. The following commands install the portable archive in your home directory.

```sh
tar -xzf pxsh-*-linux-"$(uname -m)".tar.gz
install -Dm755 pxsh/pxsh "$HOME/.local/bin/pxsh"
export PATH="$HOME/.local/bin:$PATH"
pxsh doctor
pxsh list
```

The static binary uses the system OpenSSH client and Bash. `doctor` checks local requirements without connecting. Tab completion at a shell prompt comes from that shell and its configuration. pxsh requires no completion package and ships no custom completion scripts.

**Upgrading from 0.7.x** — Restart agents and services that run under pxsh after installing 0.8.0. Restarting clears Scope assignments. Forwarded commands now run in the remote account's default shell. If a command needs Bash, include it explicitly in the command sent to SSH, for example `bash -lc 'hostname'`.

**Upgrading from earlier versions** — Close old sessions and update scripts and service units. Direct terminals now use `pxsh [HOST]` and both local launch modes use `pxsh run HOST [PROGRAM [ARGS...]]`. The old `enter` and `use` commands and the `--` separator are gone. Specify a target for every `run`. Put `-F FILE`, `--scope NAME`, `--adapter FILE`, `--path` or `--follow` before `run` or between `run` and `HOST`. Arguments after the program belong to that program.

## SSH and forwarding

Use your existing `~/.ssh/config` or specify a file with `pxsh -F /path/to/config linux-a`. `pxsh list` reads literal aliases and common `Include` files. OpenSSH evaluates connection settings. You can also pass a hostname or `user@host`. Reserve `local` for the client. If any other SSH alias conflicts with a command name, select it inside a session with `pxsh switch HOST`, e.g. `pxsh switch list`.

```sshconfig
Host linux-a
    HostName linux.example.org
    User dev
```

Verify the host and account with `ssh linux-a` first. Direct SSH terminals honor `RemoteCommand` and `RequestTTY`. Forwarding, connection checks and `exec` use `BatchMode=yes` and `RemoteCommand=none`, so set up noninteractive authentication. A failed connection check leaves the target unchanged. Failed forwarding never retries the command locally.

- **One command.** `exec` accepts an SSH host and one command string. The remote shell interprets it. For example, use `pxsh exec mac-c 'pwd'` or `pxsh exec win-b 'whoami'` with your own SSH aliases.
- **Remote terminals.** With all three streams on terminals, `exec` and forwarded Bash request a remote PTY. OpenSSH passes through window size changes. Try `pxsh exec linux-a 'top'`. Redirecting any stream disables automatic allocation. Use `pxsh exec -t linux-a 'top'` to force a PTY, or `pxsh exec -T linux-a 'hostname'` to keep stdout and stderr separate and preserve binary output.
- **Forwarded commands.** When a local tool invokes `bash -lc 'hostname'` or `bash -c 'hostname'`, pxsh sends just `hostname` to SSH, as with `pxsh exec`. The remote account's default shell interprets it. Bash startup flags such as `-l` stay on the client. Each call starts independently and local scripts are never uploaded.
- **Choosing a shell.** Use the remote shell's syntax. To request Bash explicitly on a POSIX host, include it in the command, for example `bash -lc 'echo "$BASH_VERSION"'` in an agent command or `bash -c "bash -lc 'hostname'"` at the local prompt inside `pxsh run`. Bare `bash` and `bash -s` open the remote default shell. Extra positional arguments after the command or `-s` require a POSIX-compatible remote shell with `$SHELL` set.
- **Strict mode.** By default, `run` covers `/bin/bash` and `/usr/bin/bash` in a private mount namespace, plus `PATH` and `SHELL`. It requires Linux user and mount namespaces, access to `/proc` and a writable runtime directory. Test with `pxsh run linux-a /bin/bash -c hostname`.
- **Limited mode.** If namespaces are unavailable, strict mode stops. Opt into `pxsh run --path linux-a codex` to cover only Bash calls through `PATH` or `SHELL`. **Absolute paths stay local.** Direct SSH terminals and `exec` need no private mounts.

### SSH configuration permissions in strict mode

If only strict mode reports `Bad owner or permissions on /etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf`, a root-owned file may appear to belong to `nobody` in the private user namespace. `pxsh doctor` checks configuration with `ssh -G`. A system ownership error confined to strict mode produces a `[WARN]` and returns 0 if other checks pass. If ordinary SSH also fails, check the file’s ownership and permissions first.

If you have a trusted `~/.ssh/config` and the target does not need system settings, keep strict mode and select the user configuration explicitly.

```sh
pxsh -F ~/.ssh/config doctor
pxsh -F ~/.ssh/config run linux-a codex
```

`-F` skips the default system configuration only for SSH clients started by pxsh. For direct calls from a local program, use `ssh -F ~/.ssh/config linux-a` separately.

## Switch in a terminal

In an interactive pxsh terminal, **type a full command at the start of a fresh line and press Enter**. The Linux client recognizes the following lines locally, even while connected over SSH or running a CLI. No remote installation is needed.

| Type in the terminal | Action |
| --- | --- |
| `pxsh switch` / `pxsh switch @1` | Pick a target for the session or a specific conversation. |
| `pxsh switch linux-b` / `pxsh switch local` / `pxsh switch -` | Select a host, the client or the previous target. |
| `pxsh switch @1 linux-b` / `pxsh switch @1 -` | Change only conversation 1 or restore its previous target. |
| `pxsh switch --id VALUE HOST` | Assign a host by conversation ID, even before the first Bash call. |
| `pxsh forget @N` / `pxsh forget --id VALUE` | Remove the assignment and its history without renumbering other scopes. |
| `pxsh status` / `pxsh list` | Show assignments or list hosts. |
| `pxsh scope` / `pxsh scope NAME` / `pxsh scope off` | Inspect, set or clear the conversation variable. |
| `pxsh local [--path] PROGRAM [ARGS...]` | From a direct or login terminal, start a local program with Bash forwarding. Confirm with `y` at `[y/N]`. Quoted arguments work without shell expansion. |
| `pxsh help` / `pxsh exit` | Show commands or end the session. |

Switching direct terminals keeps the previous shell open. A program started with `pxsh local` returns to the selected terminal on exit. Ordinary `pxsh run` ends when its foreground program exits.

**For keyboard input only**, a leading space passes the entire line to the foreground program. pxsh cannot infer shell context, including here-documents. Recognition is off during bracketed paste and on the alternate screen. Ordinary input, including `pxsh run` and `pxsh exec`, goes to the foreground program.

## Switch from an agent

To return from an SSH host, send **`pxsh switch local` as one Bash tool call**. Send `hostname` in the next call to verify the change. This works even if the remote host has no pxsh installed.

For a managed `bash -c` or `bash -lc` invocation, pxsh handles these standalone commands on the client regardless of the active target.

- `pxsh switch HOST`, `pxsh switch -`, `pxsh switch @N HOST`, `pxsh switch --id VALUE HOST`
- `pxsh forget @N`, `pxsh forget --id VALUE`
- `pxsh status`, `pxsh list`, `pxsh help`, `pxsh --help`, `pxsh -h`, `pxsh --version`

Use one plain command per call. Pipelines, expansions, scripts and compound commands such as `pxsh switch local && hostname` follow normal Bash routing. So do `pxsh run` and `pxsh exec`.

## One host per conversation

By default, a session shares one target. If your program passes a conversation ID to Bash, name the variable once at launch or type `pxsh scope CODEX_THREAD_ID` in the terminal.

```sh
pxsh --scope CODEX_THREAD_ID run local codex --no-daemon
```

After two conversations have each invoked Bash, use `pxsh status` to see their numbers. Type `pxsh switch @1 linux-a` and `pxsh switch @2 mac-c` to separate them.

With scope enabled, `pxsh status` lists all assignments and marks the caller's row with `[current]`, even when several conversations share a host. Keyboard input and callers without a matching ID use `@0`. Without scope, the CLI prints just the target.

Direct status queries are read-only. An agent's first Bash call registers its ID as usual, even for `pxsh status`.

- `@0` is the default for missing or empty values. Each new ID inherits that default on its first Bash call. Typing `pxsh switch linux-b` interactively changes `@0` and leaves registered conversations alone.
- When a local program invokes `pxsh switch linux-b` directly, the command uses the caller's conversation variable, falling back to `@0` within the session.
- Changing the variable name, disabling scope or restarting pxsh clears assignments. IDs appear in status output and session files. Never use a secret as the identifier. Children must inherit `PXSH_SESSION_DIR` and have access to the session files.

### Release a scope

Use `pxsh forget @1` or `pxsh forget --id abc123` to remove one assignment and its previous target. Use the full, case-sensitive ID. The default `@0` is protected. Forgetting an absent entry has no effect. A standalone managed Bash call to `forget` does not register its caller.

Other scope numbers and running commands stay unchanged. The limit is 1024 **active** IDs. A deleted number stays unused until the scope table is reset. If the ID returns, it gets a new number and inherits the current default. After the first deletion, use the updated pxsh binary for all commands in that session.

### External scope events

Optionally pass a trusted executable path with `--scope NAME`. For example, wrap a launcher that leaves a background service running.

```sh
pxsh --scope TASK_ID --adapter /path/to/adapter --follow run local ./start-service
```

pxsh starts the executable locally without arguments. Its stdin is closed to user input. Write logs to stderr. Write one UTF-8 JSON object per line to stdout and flush each line.

```json
{"event":"forget","id":"abc123"}
```

This is equivalent to `pxsh forget --id abc123` in the owning session. Send it only when the application retires the ID. Invalid or unknown events, lines over 8192 bytes and duplicate removals are ignored. The adapter may exit without stopping the program. pxsh stops the adapter on exit and excludes it from `--follow`. No adapter is bundled or started by default.

### Background services

Wrap a foreground server directly with `run` when possible. If a launcher exits after starting a daemon, use `--follow` with a program. pxsh stays in the foreground until the last descendant exits, without interactive commands. A successful launcher that leaves no live child causes pxsh to exit with status 125.

```sh
pxsh --scope CODEX_THREAD_ID --follow run local codex remote-control start
```

For a systemd user service, adapt the executable paths in this drop-in. Keep the existing environment and stop command.

```ini
[Service]
Type=exec
RemainAfterExit=no
KillMode=control-group
SuccessExitStatus=143
ExecStart=
ExecStart=%h/.local/bin/pxsh --scope CODEX_THREAD_ID --follow run local %h/.local/bin/codex remote-control start
```

**Start the daemon from scratch under pxsh.** An existing updater or server cannot be adopted. After reloading the unit, check that pxsh, the updater and the server are in the same service with `systemctl --user status codex-remote-control.service`. Stop the whole service through systemd.

From another terminal, manage the only noninteractive service with scope enabled in your runtime directory.

```sh
pxsh status
pxsh switch @1 linux-a
pxsh switch @2 mac-c
pxsh switch @0 local
```

Use the numbers shown by `pxsh status`. Interactive terminals remain independent. If multiple services match, pxsh refuses to guess. Give each service and its management commands a matching, distinct `XDG_RUNTIME_DIR`.

## Login shell

Try `pxsh --login` in a local terminal. For automatic SSH login, add `pxsh-default` as a second alias on a `Host` line, e.g. `Host linux-a pxsh-default`, keeping the actual `HostName`. Without an explicit host, pxsh uses `PXSH_DEFAULT` if set and otherwise checks the alias in login mode only. Otherwise it opens `local`.

Incoming SSH logins and noninteractive login-shell calls use local Bash. If automatic SSH login fails, choose `retry`, `local` or `exit`. To enable this for one terminal, set its startup command to `pxsh --login`.

For account-wide use, first record your current shell with `getent passwd "$(id -un)" | cut -d: -f7`. If installed at `/usr/local/bin/pxsh`, test `/usr/local/bin/pxsh --login`, check that its path appears in `/etc/shells` and run `chsh -s /usr/local/bin/pxsh`. Keep a working terminal open while testing another login. **Restore the previous shell before removing or moving pxsh.**

## Build and package

Requires Linux, Rust 1.85 or newer, Cargo and Make. Tests also use Python 3, Bash and Linux PTYs. The direct Rust dependencies are `libc` and `serde_json`.

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
make
make test
make install
```

The default build uses musl and installs under `~/.local`. For the native system toolchain and a staged package under `/usr`, use the following targets.

```sh
make native
make test-native
make install-native PREFIX=/usr DESTDIR="$PWD/pkg"
```

Both install targets include the binary, manual page and MIT license. Native builds leave stripping and link-time optimization to the packager. Integration tests use a simulated SSH client and local PTYs. Strict-mode tests may skip when the kernel restricts user namespaces. See [pxsh(1)](man/pxsh.1) for the command reference.

[MIT](LICENSE) © 2026 SunSi12138
