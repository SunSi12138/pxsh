# pxsh

[English](README.md) · [命令手册](man/pxsh.1) · [下载](https://github.com/SunSi12138/pxsh/releases)

在 Linux 本机运行 CLI，随时切换它调用 Bash 时使用的 SSH 主机。各终端独立，同一个后台服务里的不同对话也可以分别选主机。只需在 Linux 客户端安装 pxsh。

```sh
pxsh run linux-a
```

在打开的本地 Shell 里输入 `hostname` 显示本机名，输入 `bash -c hostname` 显示远端主机名。另起一行，直接输入 **`pxsh switch linux-b`** 并回车。下一次 Bash 调用就会发往 `linux-b`。用 **`pxsh status`** 查看当前目标。正在运行的命令仍留在原主机。

| 命令 | 执行位置 |
| --- | --- |
| `pxsh` | 打开默认目标的终端，没有配置时进入本机 `local`。 |
| `pxsh linux-a` | 直接进入 SSH 终端，普通输入交给远端 Shell。 |
| `pxsh exec linux-a 'hostname'` | 通过 SSH 执行一条命令，返回远端退出码。 |
| `pxsh run linux-a` | 打开本地 Bash，后续启动的 Bash 转发到 `linux-a`。 |
| `pxsh run linux-a PROGRAM [ARGS...]` | 启动本地程序，后续 Bash 调用同样转发。 |
| `pxsh run local PROGRAM` | 先在本机执行，需要时再切换到 SSH 主机。 |
| `pxsh list` / `pxsh status` | 列出主机，或查看当前目标和对话分配。 |

启动本地 CLI 可以用 `pxsh run linux-a codex --no-daemon`。已在会话外运行的服务不会被接管。直接读写文件、调用内置编辑工具或绕过 Bash 启动程序时，操作仍可能发生在本机。pxsh 不提供文件隔离。

## 安装

[发布工作流](.github/workflows/release.yml)为 Linux x86-64 和 ARM64 构建便携压缩包 `.tar.gz`、Debian 软件包 `.deb` 和 RPM 软件包 `.rpm`。这些包由项目自行构建，尚未进入发行版官方仓库。安装不会更改登录 Shell。

在[发布页](https://github.com/SunSi12138/pxsh/releases)选择与客户端架构相符的文件，同时下载同一版本的 `SHA256SUMS`。在只放这两个文件的目录里执行 `sha256sum --ignore-missing -c SHA256SUMS`。还可用 GitHub CLI 核验构建来源，将 `FILENAME` 换成实际文件名，运行 `gh attestation verify FILENAME --repo SunSi12138/pxsh`。

校验通过后，用系统包管理器安装软件包。Arch Linux 用户可使用发布时生成的源码构建脚本 `PKGBUILD`，其中已填入版本和 SHA-256 校验值。要将便携包安装到个人目录，可执行以下命令。

```sh
tar -xzf pxsh-*-linux-"$(uname -m)".tar.gz
install -Dm755 pxsh/pxsh "$HOME/.local/bin/pxsh"
export PATH="$HOME/.local/bin:$PATH"
pxsh doctor
pxsh list
```

静态二进制使用本机的 OpenSSH 客户端和 Bash。`doctor` 只检查本机条件，不连接远端。终端里的 Tab 补全由当前 Shell 及其配置提供。pxsh 不依赖补全包，也不附带专用补全脚本。

**从 0.7.x 升级**到 0.8.0 后，请重启由 pxsh 启动的 Agent 和服务。重启会清空 Scope 的目标分配。转发的命令现在由远端账户的默认 Shell 解释。需要 Bash 时，请在发给 SSH 的命令中显式调用，例如 `bash -lc 'hostname'`。

**从更早版本升级**时，先退出旧会话，更新脚本和服务配置。直接进入终端统一用 `pxsh [HOST]`，两种本地启动方式统一用 `pxsh run HOST [PROGRAM [ARGS...]]`。旧的 `enter`、`use` 命令和 `--` 分隔符已移除。`run` 必须指定目标。`-F FILE`、`--scope NAME`、`--adapter FILE`、`--path` 和 `--follow` 可以放在 `run` 之前或 `run` 与 `HOST` 之间。程序名之后的参数全部交给该程序。

## SSH 和 Bash 转发

直接使用现有的 `~/.ssh/config`，也可以用 `pxsh -F /path/to/config linux-a` 指定文件。`pxsh list` 读取具体的主机别名和常见的 `Include` 文件，连接参数由 OpenSSH 解析。也可以直接指定主机名或 `user@host`。`local` 是本机保留名。其他 SSH 别名若与命令同名，可在会话里用 `pxsh switch HOST` 选择，例如 `pxsh switch list`。

```sshconfig
Host linux-a
    HostName linux.example.org
    User dev
```

首次连接请先用 `ssh linux-a` 核对主机和账号。直接进入 SSH 终端时沿用 `RemoteCommand` 和 `RequestTTY`。转发、连接检查和 `exec` 使用 `BatchMode=yes` 和 `RemoteCommand=none`，需要配置非交互认证。连接检查失败时保留当前目标。转发失败的命令不会自动改在本机执行。

- **单条命令**可用 `exec`，传入 SSH 主机和一个完整的命令字符串，由远端 Shell 解释。例如配置好相应别名后，可用 `pxsh exec mac-c 'pwd'` 或 `pxsh exec win-b 'whoami'`。
- **远端伪终端（PTY）** 在标准输入、输出、错误输出都连着终端时，由 `exec` 和转发的 Bash 自动申请，窗口尺寸变化由 OpenSSH 同步。可以试试 `pxsh exec linux-a 'top'`。重定向任一数据流时默认关闭。用 `pxsh exec -t linux-a 'top'` 强制申请，或用 `pxsh exec -T linux-a 'hostname'` 禁用，以保留二进制数据和独立的错误输出。
- **命令转发**。本地工具调用 `bash -lc 'hostname'` 或 `bash -c 'hostname'` 时，pxsh 和 `pxsh exec` 一样，只把 `hostname` 交给远端账户的默认 Shell。远端无需安装 Bash，也不会收到 `-l` 等本地启动选项。每次调用都独立执行，pxsh 不会上传本地脚本。
- **指定 Shell**。命令应符合远端默认 Shell 的语法。在 POSIX 主机上需要 Bash 时，可让 Agent 直接执行 `bash -lc 'echo "$BASH_VERSION"'`。如果是在 `pxsh run` 打开的本地终端里输入，则用 `bash -c "bash -lc 'hostname'"`，外层触发转发，内层指定远端 Bash。单独调用 `bash` 或 `bash -s` 会启动远端默认 Shell。若在命令字符串或 `-s` 后附加位置参数，远端 Shell 需兼容 POSIX 并设置 `$SHELL`。
- **严格模式**是 `run` 的默认行为。除设置 `PATH` 和 `SHELL` 外，还在私有挂载命名空间内覆盖 `/bin/bash` 和 `/usr/bin/bash`。需要可用的 Linux 用户和挂载命名空间、可访问的 `/proc` 和可写的运行目录。可用 `pxsh run linux-a /bin/bash -c hostname` 验证。
- **仅靠路径转发**适用于无法创建命名空间的系统。严格模式此时会停止。显式选择 `pxsh run --path linux-a codex` 只转发通过 `PATH` 或 `SHELL` 调用的 Bash，**绝对路径仍在本机执行**。直接进入 SSH 终端和 `exec` 都不需要私有挂载。

### 严格模式下的 SSH 配置权限报错

如果只有严格模式报 `Bad owner or permissions on /etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf`，可能是 root 拥有的文件在私有用户命名空间中显示为 `nobody`。`pxsh doctor` 会用 `ssh -G` 检查配置。仅严格模式出现这类系统配置错误时显示 `[WARN]`，其他检查通过时返回 0。若普通终端也报错，请先检查文件属主和权限。

如果已有可信的 `~/.ssh/config`，且目标不依赖系统配置，可保留严格模式并显式指定用户配置。

```sh
pxsh -F ~/.ssh/config doctor
pxsh -F ~/.ssh/config run linux-a codex
```

`-F` 会跳过默认系统配置，只影响 pxsh 启动的 SSH。在本地程序中直接调用 `ssh` 时，需单独使用 `ssh -F ~/.ssh/config linux-a`。

## 终端内切换

在 pxsh 交互终端里，**从新行开头直接输入完整命令并回车**。无论当前是本地 Shell、SSH 终端还是 CLI，下面这些输入都由 Linux 客户端处理，远端无需安装 pxsh。

| 直接在终端输入 | 作用 |
| --- | --- |
| `pxsh switch` / `pxsh switch @1` | 打开选择菜单，或为指定对话选主机。 |
| `pxsh switch linux-b` / `pxsh switch local` / `pxsh switch -` | 切到指定主机、本机或上一目标。 |
| `pxsh switch @1 linux-b` / `pxsh switch @1 -` | 只切换第 1 个对话，或恢复它的上一目标。 |
| `pxsh switch --id VALUE HOST` | 按对话标识指定主机，也可在首次调用 Bash 前预先分配。 |
| `pxsh forget @N` / `pxsh forget --id VALUE` | 删除指定记录及其历史目标，保留其他编号。 |
| `pxsh status` / `pxsh list` | 查看分配情况，或列出主机。 |
| `pxsh scope` / `pxsh scope NAME` / `pxsh scope off` | 查看、设置或关闭用于区分对话的环境变量。 |
| `pxsh local [--path] PROGRAM [ARGS...]` | 在直接进入的终端或登录终端中启动本地程序，转发其 Bash 调用。看到 `[y/N]` 时输入 `y` 确认。参数可带引号，不执行 Shell 展开。 |
| `pxsh help` / `pxsh exit` | 查看命令或结束会话。 |

在终端间切换时，原 Shell 保持打开。用 `pxsh local` 启动程序，退出后回到当前选中的终端。普通 `pxsh run` 随前台程序退出而结束。

**仅在键盘输入时**，行首加一个空格就能把整行原样交给前台程序。pxsh 无法判断当前是否在输入 here-document 等 Shell 内容。在括号粘贴和备用屏幕模式下，pxsh 暂停识别。包括 `pxsh run` 和 `pxsh exec` 在内的普通输入会交给前台程序。

## Agent 切换主机

要从 SSH 主机切回本机，让 Agent **单独调用一次 Bash，执行 `pxsh switch local`**。下一次调用再执行 `hostname`，即可验证切换结果。远端无需安装 pxsh。

当 Agent 通过 pxsh 托管的 `bash -c` 或 `bash -lc` 单独执行以下命令时，无论当前目标是哪台主机，pxsh 都在本机处理。

- `pxsh switch HOST`、`pxsh switch -`、`pxsh switch @N HOST`、`pxsh switch --id VALUE HOST`
- `pxsh forget @N`、`pxsh forget --id VALUE`
- `pxsh status`、`pxsh list`、`pxsh help`、`pxsh --help`、`pxsh -h`、`pxsh --version`

每次只传一条简单命令。管道、Shell 展开、脚本和 `pxsh switch local && hostname` 这类组合命令仍按当前目标执行。`pxsh run` 和 `pxsh exec` 也遵循原有转发规则。

## 每个对话单独选主机

默认情况下，同一会话共用一个目标。如果程序调用 Bash 时会传入对话标识，启动时指定一次变量名即可，也可在终端输入 `pxsh scope CODEX_THREAD_ID`。

```sh
pxsh --scope CODEX_THREAD_ID run local codex --no-daemon
```

让两个对话各调用一次 Bash，然后输入 `pxsh status` 查看编号。用 `pxsh switch @1 linux-a` 和 `pxsh switch @2 mac-c` 给它们分别指定主机。

启用 scope 后，`pxsh status` 列出所有分配。即使多个对话共用同一主机，也只有当前对话那一行带有 `[current]`。直接在终端键入命令或找不到匹配的对话标识时，标记默认行 `@0`。未启用 scope 时，命令行只输出目标名称。

直接查询状态不会登记新对话。如果 Agent 首次调用 Bash 就执行 `pxsh status`，pxsh 会照常登记该对话。

- 变量缺失或为空时使用默认目标 `@0`。新标识第一次调用 Bash 时继承当时的默认目标。在终端直接输入 `pxsh switch linux-b` 只改 `@0`，已登记对话不受影响。
- 本地程序直接调用 `pxsh switch linux-b` 时，命令会按调用者的对话变量选择目标。会话内没有对话标识时使用 `@0`。
- 更换变量名、关闭 scope 或重启 pxsh 都会清空对话分配。标识会显示在状态列表中并写入会话文件，请勿使用敏感信息。子进程需继承 `PXSH_SESSION_DIR` 且能访问会话文件。

### 释放 Scope 记录

用 `pxsh forget @1` 或 `pxsh forget --id abc123` 删除一条记录的当前目标和上一个目标。请使用区分大小写的完整 ID。默认目标 `@0` 不能删除。重复删除不存在的记录没有副作用。在托管 Bash 中单独执行 `forget` 不会登记调用者。

删除不会中断正在执行的命令，也不会改变其他记录的编号。最多可同时保留 1024 个 ID。删除会立即释放容量，清空整张分配表前不会复用旧编号。同一 ID 再次出现时会获得新编号，并继承当时的默认目标。首次删除后，请统一使用新版 pxsh 管理该会话。

### 外部 Scope 事件

启用 `--scope NAME` 时，可用 `--adapter` 指定可信的本地可执行文件。以下示例适用于启动器派生后台服务后退出的场景。

```sh
pxsh --scope TASK_ID --adapter /path/to/adapter --follow run local ./start-service
```

pxsh 不带参数启动适配器，标准输入接到 `/dev/null`。日志写入 stderr，stdout 只发送 UTF-8 JSON Lines，每行一个对象，发送后刷新缓冲区。

```json
{"event":"forget","id":"abc123"}
```

该事件等同于在所属会话中执行 `pxsh forget --id abc123`。只在应用确认 ID 已失效时发送。无效事件、未知事件、超过 8192 字节的行和重复删除都会被忽略。适配器异常退出不会中断主程序，也不会延长 `--follow` 的等待时间。pxsh 退出时会清理适配器。默认不启动适配器，项目也不附带适配器。

### 后台服务

如果服务器本身常驻前台，直接用 `run` 启动即可。如果启动器派生后台进程后退出，运行程序时加 `--follow`。pxsh 会留在前台，直到最后一个后代进程退出，期间不提供交互命令。若启动器成功退出却没有留下存活的子进程，pxsh 返回 125。

```sh
pxsh --scope CODEX_THREAD_ID --follow run local codex remote-control start
```

以下是 systemd 用户服务的覆盖配置。请按实际安装位置调整路径，保留原服务的环境和停止命令。

```ini
[Service]
Type=exec
RemainAfterExit=no
KillMode=control-group
SuccessExitStatus=143
ExecStart=
ExecStart=%h/.local/bin/pxsh --scope CODEX_THREAD_ID --follow run local %h/.local/bin/codex remote-control start
```

**首次迁移时，确保后台服务从 pxsh 内全新启动。** 已经运行的更新器和服务器不会被接管。重新加载配置并启动服务后，用 `systemctl --user status codex-remote-control.service` 确认 pxsh、更新器和服务器都在同一服务内。需要停止时，通过 systemd 整体停止。

从其他终端执行以下命令，可以管理当前运行目录中唯一启用了 scope 的无终端服务。

```sh
pxsh status
pxsh switch @1 linux-a
pxsh switch @2 mac-c
pxsh switch @0 local
```

编号以 `pxsh status` 显示为准。交互终端仍各自独立。匹配到多个后台服务时，pxsh 会报错。可为每个服务设置独立的 `XDG_RUNTIME_DIR`，管理命令使用与目标服务相同的目录。

## 登录后自动连接

先在本机终端试用 `pxsh --login`。需要自动连接时，在现有的 `Host` 行加上别名 `pxsh-default`，例如 `Host linux-a pxsh-default`，保留实际的 `HostName`。省略主机时优先使用 `PXSH_DEFAULT`，未设置时只有登录模式会查找该别名。都没有配置时进入 `local`。

通过 SSH 登录本机或非交互调用登录 Shell 时使用本机 Bash。自动连接失败后可选 `retry` 重试、`local` 进入本机，或 `exit` 退出。只想对某个终端生效时，将它的启动命令设为 `pxsh --login` 即可。

如果要修改整个账户的登录 Shell，先用 `getent passwd "$(id -un)" | cut -d: -f7` 记下原 Shell。以安装在 `/usr/local/bin/pxsh` 为例，先测试 `/usr/local/bin/pxsh --login`，确认路径已列入 `/etc/shells`，再执行 `chsh -s /usr/local/bin/pxsh`。保留一个可用的本地终端，另开登录验证。**卸载或移动 pxsh 前务必先恢复原登录 Shell。**

## 构建和打包

需要 Linux、Rust 1.85 或更高版本、Cargo 和 Make。测试还会用到 Python 3、Bash 和 Linux 伪终端。直接依赖的 Rust crate 为 `libc` 和 `serde_json`。

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
make
make test
make install
```

默认构建使用 musl，安装前缀为 `~/.local`。要使用系统原生工具链，为发行版准备以 `/usr` 为前缀的打包目录，可执行以下命令。

```sh
make native
make test-native
make install-native PREFIX=/usr DESTDIR="$PWD/pkg"
```

两种安装方式均包含二进制、手册页和 MIT 许可证。原生构建默认交由打包者决定是否剥离符号和启用链接时优化。集成测试使用模拟 SSH 客户端和本机伪终端。内核限制用户命名空间时可能跳过严格模式测试。完整命令参考见 [pxsh(1)](man/pxsh.1)。

[MIT](LICENSE) © 2026 SunSi12138
