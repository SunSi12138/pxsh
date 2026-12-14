# pxsh

在 Linux 上给每个终端选一台 SSH 主机。本地 Agent 可以一直运行，切换目标后，它新发起的 Bash 调用会发往新主机。

```sh
pxsh use linux-a
codex
```

按 **Ctrl+]**，输入 `switch linux-b` 并回车即可切换。退出 Codex 后仍在本地终端，输入 `exit` 回到启动 pxsh 前的环境。无需设置环境变量或更改系统登录 Shell。

| 命令 | 效果 |
| --- | --- |
| `pxsh --login` | 试用[登录后自动连接](#登录后自动连接)，未设置默认主机时直接进入本机 |
| `pxsh use linux-a` | 打开本地 Bash，后续启动的 Bash 走 SSH，适合连续使用多个本地程序 |
| `pxsh run linux-a -- codex --no-daemon` | 启动独立交互式 Codex，后续 Bash 走 SSH，程序退出时结束会话 |
| `pxsh --scope CODEX_THREAD_ID run --follow local -- codex remote-control start` | 跟随后台服务，按对话选择主机，详见[无终端服务](#无终端服务) |
| `pxsh enter linux-a` | 直接进入远端 SSH 终端，后续输入都交给远端 |
| `pxsh exec linux-a 'hostname'` | 原样传给 SSH 执行一次，返回远端退出码 |

**`use` 里直接输入 `hostname` 显示本机名，输入 `bash -c hostname` 显示远端主机名。** Agent 直接读写文件、运行其他程序或使用插件仍可能发生在本机。详见[工作边界](#5-工作边界)。

## 1. 安装和检查

从 [GitHub Releases](https://github.com/SunSi12138/pxsh/releases/latest) 下载与 **Linux 客户端** 架构相符的静态包。用 `uname -m` 查看架构，x86-64 选 `x86_64`，ARM64 选 `aarch64`。同时下载 `SHA256SUMS`，在只放本次下载文件的目录中运行以下命令。

```sh
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf pxsh-*-linux-"$(uname -m)".tar.gz
cd pxsh
./pxsh doctor
install -Dm755 ./pxsh "$HOME/.local/bin/pxsh"
export PATH="$HOME/.local/bin:$PATH"
pxsh list
```

本机需要 OpenSSH 客户端。`doctor` 检查私有挂载、Linux 伪终端和 ssh 程序，不连接远端。`use` 和 `run` 的严格模式依赖 Linux 用户及挂载命名空间、可读的 /proc 和可写的用户运行目录。部分系统或容器会限制这些功能。`enter` 和 `exec` 无需挂载权限。

从旧版本升级前请退出旧会话。0.4 起 `local` 是本机保留名。若 SSH 配置中已有 `Host local`，请先换一个别名。旧会话记录无法被新版读取。`exec` 只接受 SSH 主机。

0.3 起忽略 SSH 配置中的 `# pxsh-shell`、`# pxsh-cwd` 及旧版同类注释。若之前依赖指定目录，请先确认远端实际工作目录。

## 2. 直接使用 SSH 配置

复用 `~/.ssh/config` 中的 Host 别名即可。连接参数、身份验证、跳板和连接复用由 OpenSSH 处理。pxsh 不写入 SSH 配置。

```sshconfig
Host linux-a
    HostName linux.example.org
    User dev

Host windows-b
    HostName win.example.org
    User dev

Host mac-c
    HostName mac.example.org
    User dev
```

- `pxsh list` 和主机选择菜单读取具体的 Host 别名及常用 Include 文件，跳过通配符和否定项。列表不计算 Match 条件。显式指定别名、主机名或 user@host 时直接交给 SSH。使用 `pxsh -F /path/to/config use linux-a` 可指定配置文件。
- `enter` 沿用 SSH 的登录行为，包括 `RemoteCommand` 和 `RequestTTY`。远端环境决定默认 Shell 和起始目录。
- `exec` 将一条命令原样交给 SSH，由远端解释。需要特定 Shell 或目录时直接写进命令。pxsh 不探测 Shell，也不转换不同系统的命令语法。
- 首次使用请先用普通 ssh 核对主机指纹和账号。`enter` 支持交互登录。单次命令、转发和连接检查使用 `BatchMode=yes`，需要可用的非交互认证。显式命令会传入 `RemoteCommand=none`，避免与登录命令冲突。若登录命令会切到其他环境，请先核对单次命令的执行位置。

```sh
pxsh linux-a                                     # 等价于 pxsh enter linux-a
pxsh exec linux-a 'cd /srv/app && git status'
pxsh exec mac-c 'zsh -c "pwd"'
pxsh exec windows-b 'pwsh -NoProfile -Command "Get-Location"'
```

上述示例要求远端能解释对应语法并已安装所调用的程序。Windows 可以直接使用远端默认 Shell 支持的命令。`use` 和 `run` 转发的 Bash 调用需要远端能运行 `bash` 并能解析 POSIX 引号，默认使用 cmd.exe 的主机不满足这个条件。

### 登录后自动连接

如果希望一打开终端就进入 SSH 主机，在已有的 Host 行上增加别名 `pxsh-default`。请保留真实的 HostName，首次连接先用普通 SSH 验证该别名。

```sshconfig
Host linux-a pxsh-default
    HostName linux.example.org
    User dev
```

在本机交互终端运行 `pxsh --login` 试用。登录模式依次查找 `PXSH_DEFAULT`、旧版 `RENV_DEFAULT`、SSH 配置中明确声明的 `pxsh-default`。都没有时直接进入 `local`。按 **Ctrl+]** 后输入 `switch` 可打开环境列表。每个终端单独选择，切换不会修改默认值。

- 进入远端后，按 **Ctrl+]** 再输入 `local codex`。Codex 在本机启动，后续 Bash 调用发到当前主机。若本地程序依赖启动脚本添加的 PATH，请使用完整路径。自动连接前 pxsh 不会读取本地 Bash 的启动脚本。
- 按 **Ctrl+]** 输入 `switch local` 切回本机。若正在运行本地 Agent，新 Bash 调用也改为本地执行。用 `switch -` 切回上一目标，原有进程不会迁移。
- 从外部通过 SSH 登录这台 Linux 机器时，登录入口检测到 `SSH_CONNECTION`、`SSH_CLIENT` 或 `SSH_TTY` 会启动本机 Bash，避免再次自动连接。需要继续连接其他机器时显式运行 `pxsh enter HOST` 即可。
- 没有活动会话时，`pxsh -c`、`pxsh -lc` 及非交互登录调用交给本地 Bash。作为 Bash 转发入口运行时若会话丢失，pxsh 仍会拒绝执行。
- 登录时若 SSH 连接失败，输入 `retry` 重试、`local` 明确进入本机或 `exit` 退出。会话目录不可用时，选择 `local` 可进入独立 Bash 修复，此时没有控制栏。

### 可选安装为当前用户的登录 Shell

只想让特定终端自动连接，可以将该终端的启动命令设为 `pxsh --login`。使用 `chsh` 则会更改当前账户的登录 Shell，影响使用该设置的其他程序。终端如果指定了其他启动命令，仍会使用原来的命令。

先确认本机已安装 Bash 和 OpenSSH，记下第一条命令显示的原登录 Shell。以下操作从解压出的 `pxsh` 目录执行，安装到固定的系统路径。

```sh
getent passwd "$(id -un)" | cut -d: -f7
sudo install -o root -g root -m 0755 ./pxsh /usr/local/bin/pxsh
/usr/local/bin/pxsh --login
```

确认自动连接、`switch local` 和退出均正常后，保留一个已登录的本地终端，再执行以下命令。普通用户的 `chsh` 通常要求路径已在 `/etc/shells` 中。

```sh
grep -Fxq /usr/local/bin/pxsh /etc/shells || printf '%s\n' /usr/local/bin/pxsh | sudo tee -a /etc/shells
chsh -s /usr/local/bin/pxsh
```

另开一次本机登录验证，已有会话不会改变。**卸载或移动 pxsh 前先恢复原登录 Shell**，例如原来是 Bash 就运行 `chsh -s /bin/bash`，确认可以重新登录后再删除二进制。若文件已被移除，登录入口自身的恢复功能也无法启动。

## 3. 终端里的操作

在交互终端运行 `pxsh`、`pxsh enter` 或 `pxsh use`，省略主机名时依次使用 `PXSH_DEFAULT`、旧版 `RENV_DEFAULT` 中的第一个非空值。两者都未设置时直接进入 `local`。`pxsh-default` 别名仅在登录模式下自动使用。通过管道给 `pxsh use` 传入命令时，仍需指定目标或设置默认主机环境变量。

按 **Ctrl+]** 打开本地控制栏，在 `pxsh>` 后输入命令并按回车。按 Esc、Ctrl+C 或直接回车返回。控制栏不执行 Shell 展开，带空格的本地参数可用引号。

| 控制命令 | 效果 |
| --- | --- |
| `switch` | 从主机列表选择编号或别名，主机编号 `0` 表示本机 |
| `switch linux-b` | 切换到指定的 SSH 主机 |
| `switch local` | 切换到本机，与 SSH 主机分别保留终端状态 |
| `switch -` | 返回上一个目标 |
| `list` / `status` | 查看环境列表或当前目标和对话分配 |
| `scope` / `scope NAME` / `scope off` | 查看、启用或关闭[同一终端内的对话隔离](#同一终端内的对话隔离) |
| `local pi` | 在登录或 `enter` 会话中，从启动 pxsh 的本地目录运行 pi，使用严格 Bash 转发 |
| `local --path pi` | 同上，仅使用 PATH 与 SHELL 转发 |
| `back` | 关闭控制栏 |
| `send ctrl-]` | 把保留的 Ctrl+] 发送给前台程序 |
| `exit` | 结束本次 pxsh 及其持有的终端 |

在登录模式或 `enter` 中切换主机时，旧终端暂留，切回后可以继续原来的 cd、export 和进程。每个后台终端最多缓存最近 128 KiB 输出。前台 SSH 退出时会话结束，远端自行脱离终端的进程可能继续运行。

在 `use` 中可以直接启动本地程序。若已在会话内，使用控制栏切换目标。由 `run` 启动的程序退出后，pxsh 返回它的退出码。由控制栏 `local` 启动的程序退出后返回当前目标的终端。

### 同一终端内的对话隔离

默认情况下，所有对话共用一个目标。如果本地 Agent 启动 Bash 时会传入对话标识，可以在启动 pxsh 时指定一次变量名，也可以在运行中按 **Ctrl+]** 输入 `scope CODEX_THREAD_ID`。

```sh
pxsh --scope CODEX_THREAD_ID run linux-a -- codex --no-daemon
```

`--scope NAME` 放在 `use`、`run` 或 `enter` 前面。上例用 `--no-daemon` 让交互式 Codex 在当前会话内执行。多个客户端共用一个 Codex 服务时，请看下面的[无终端服务](#无终端服务)用法。

让两个对话各调用一次 Bash，再按 **Ctrl+]** 输入 `status` 或 `scopes` 查看编号和目标。

```text
Scope  CODEX_THREAD_ID
@0  default  linux-a
@1  alpha  linux-a
@2  beta  linux-a
```

- `switch @1 gpu` 只把 `alpha` 的后续 Bash 调用切到 `gpu`。`switch @1 local` 切到本机，`switch @1 -` 回到该对话的上一目标。运行中的进程不迁移。
- `switch` 先选对话再选主机，`switch @1` 直接为该对话选主机。控制栏中的 `enter` 与 `switch` 等效。
- `switch mac-c` 等同于 `switch @0 mac-c`，只改默认目标。变量缺失或为空时使用 `@0`。新标识在首次调用 Bash 时继承当时的默认目标，之后独立切换。

重复设置同一变量会保留已有分配。更换变量名或执行 `scope off` 会清空对话分配，保留默认目标。标识会写入会话记录并显示在状态列表中，请勿选用密码、令牌等敏感变量。每个 pxsh 会话最多记录 1024 个标识，每个标识须为不含空白和控制字符的 UTF-8 文本，最长 256 字节。

仅影响当前 pxsh 会话中 `use`、`run` 或控制栏 `local PROGRAM` 拦截到的 Bash 调用。直接登录的 SSH 终端和 Agent 内置的文件读写工具不按对话切换。受限环境需允许读取会话目录、首次登记标识时写入记录，以及访问目标 SSH 主机。

### 无终端服务

按服务的启动方式选择命令。

- 如果 systemd 直接运行常驻程序，例如 `codex app-server`，在原命令前加 `/绝对路径/pxsh --scope CODEX_THREAD_ID run local --`，保留原程序路径、监听地址和参数。
- 如果启动器派生后台进程后退出，例如 PID 模式的 `codex remote-control start`，用 `run --follow`。pxsh 保持在前台，接管启动器留下的后台子进程，直到最后一个后代退出。此模式不打开控制栏。启动器成功退出却没有留下存活的子进程时，pxsh 报错并返回 125。

以下是第二种情形的 systemd 用户服务覆盖配置示例。假设两个程序都安装在 `~/.local/bin`，请换成实际路径。保留原服务的环境和停止命令。

```ini
[Service]
Type=exec
RemainAfterExit=no
KillMode=control-group
SuccessExitStatus=143
ExecStart=
ExecStart=%h/.local/bin/pxsh --scope CODEX_THREAD_ID run --follow local -- %h/.local/bin/codex remote-control start
```

**首次迁移要让服务从 pxsh 内全新启动。** 已经运行的更新器和服务不会被收进新会话。可在下次冷启动时让 systemd 先启动它们，避免其他客户端抢先启动。预期状态为 `active (running)`。用 `systemctl --user status` 检查 pxsh、更新器和 app-server 是否在同一服务内，再用实际对话验证。只看 pxsh 存活无法确认服务健康。单独终止 pxsh 也不会主动停止已脱离的进程，应通过服务管理器整体停止。

示例保留 `local` 作为未分配对话和无标识调用的默认目标，便于更新器在本机执行维护命令。按对话单独分配远端即可。

### 查看和切换对话

从普通终端运行以下命令。pxsh 会自动选择当前用户运行目录中唯一启用了 `scope` 的后台服务。交互终端不参与这个选择。

```sh
pxsh status
pxsh switch @1 linux-a
pxsh switch @2 win-b
pxsh switch @1 -
pxsh switch @0 local
```

如果已知完整的对话标识，可在首次调用 Bash **之前**执行 `pxsh switch --id 对话标识 linux-a`。否则首次 Bash 会在当时的默认目标执行。切换失败不改动已有分配。pxsh 重启后对话编号和分配都会重置。

在 pxsh 启动的本地程序或本地终端里，`pxsh status` 和 `pxsh switch` 优先操作所属会话。带有当前对话变量的本地进程可以直接执行 `pxsh switch linux-a`，只改变该对话的目标。没有对话变量时，在会话内使用默认目标，在外部请明确指定 `@0` 或对话。

当前会话已失效，或从外部查到多个后台服务时，命令会报错，目标保持不变。每个服务可使用独立的 `XDG_RUNTIME_DIR`，管理命令使用与对应服务相同的目录。同一用户下的进程仍可访问会话记录。

## 4. 两个本地 Agent 同时工作

在两个 Linux 终端分别运行以下命令，程序名可换成已安装的本地 CLI。

```sh
pxsh run linux-a -- pi
pxsh run mac-c -- codex
```

每个交互终端独立选择目标。在对应终端按 **Ctrl+]** 输入 `switch linux-b`，输入 `switch -` 可返回上一目标。0.6 起移除了按终端编号跨终端切换的接口。

- 为本地程序选择远端或切换到新主机时，通过 SSH 执行 `exit 0` 检查连接。切到本机和在控制栏直接恢复已打开的交互终端无需重连。连接失败时保留旧目标，转发失败不会自动回落本地。检查不会验证远端 Bash 是否已安装。
- 已启动的 Bash 和正在执行的任务仍属于原主机。只有新建的 Bash 使用新目标。Agent 的对话上下文不会自动改变，切换系统或项目时请提醒它。
- 各次转发是独立执行。交互 SSH 里的 cd、export 和本地终端的工作目录不会自动传给下一次调用。要共享上下文，请在同一条命令内完成多步操作。
- 标准流不全是终端时，`run` 和 `use` 不启用控制栏。需要从外部按对话切换时，在服务启动时配置 `--scope`。

## 5. 工作边界

**只覆盖 Bash 入口。** 默认在本地程序的私有挂载视图中映射 `/bin/bash` 和 `/usr/bin/bash`，并设置该会话的 PATH 与 SHELL。系统 Bash 保持原样。pxsh 不提供文件隔离。

- 支持 Bash 常见的 `-c`、`-lc`、`-l -c`、`-s`、交互式调用和位置参数。不会上传本地脚本文件。不支持的调用会报错。若 CLI 自身是 Bash 启动脚本，请用 `pxsh run linux-a -- PROGRAM`，可识别常见的无参数 Bash shebang。多级 Bash 包装脚本及依赖绝对 Bash 路径的 SSH 辅助程序仍可能不兼容。
- 本地程序直接访问文件、直接启动 Git 或 Python、调用独立的 sh/zsh、MCP 或其他工具时，操作仍可能留在本机。远端 Bash 内启动的子命令在远端运行。
- 用 `pxsh run linux-a -- /bin/bash -c hostname` 验证绝对路径转发。若系统禁用了用户命名空间，严格模式会停止。可显式选择 `pxsh use --path linux-a` 或 `pxsh run --path linux-a -- pi`。此时仅转发通过 PATH 查找 bash 或遵守 SHELL 设置的调用，绝对路径仍在本机。
- 子进程需要继承 PXSH_SESSION_DIR。若程序清空环境或创建独立文件系统，转发可能失败。会话记录位于 `$XDG_RUNTIME_DIR/pxsh` 或用户缓存目录，包含配置文件路径、当前和上一主机。切换时原子替换，正常退出自动清理。

## 6. 从源码构建

需要 Linux、Rust 1.89 或更高版本、Cargo 和 make。默认使用 musl 静态链接，唯一外部 crate 是 `libc`。测试还需要 Python 3、Bash 和 Linux PTY。

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
make
make test
make install
```

默认安装到 `~/.local/bin`，可用 `make install PREFIX=/usr/local` 更改。在 x86-64 上交叉编译 ARM64 版本可运行以下命令。

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --locked --release --target aarch64-unknown-linux-musl
```

测试使用临时 SSH 配置、模拟服务器和真实 Linux PTY，不连接外部主机。内核禁止创建用户命名空间时，严格模式测试显示为跳过。

推送与 Cargo.toml 版本匹配的 `vX.Y.Z` 标签后，GitHub Actions 验证 Linux x86-64 与 ARM64 构建，在 x86-64 上运行集成测试，并将两个安装包和 SHA-256 校验文件发布到同一版本。
