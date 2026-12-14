# pxsh

在 Linux 上给每个终端选一台 SSH 主机。本地 Agent 可以一直运行，切换目标后，它新发起的 Bash 调用会发往新主机。

```sh
pxsh use linux-a
codex
```

按 **Ctrl+]**，输入 `switch linux-b` 并回车即可切换。退出 Codex 后仍在本地终端，输入 `exit` 回到启动 pxsh 前的环境。无需设置环境变量或更改系统登录 Shell。

| 命令 | 效果 |
| --- | --- |
| `pxsh use linux-a` | 打开本地 Bash，后续启动的 Bash 走 SSH，适合连续使用多个本地程序 |
| `pxsh run linux-a -- codex` | 只启动一个本地程序，后续 Bash 走 SSH，程序退出时结束会话 |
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

从旧版本升级前请退出旧会话。0.3 起忽略 SSH 配置中的 `# pxsh-shell`、`# pxsh-cwd` 及旧版同类注释。若之前依赖指定目录，请先确认远端实际工作目录。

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

## 3. 终端里的操作

`pxsh use` 或 `pxsh enter` 省略主机名时可从列表选择。若已设置 `PXSH_DEFAULT` 或旧版 `RENV_DEFAULT`，则依次优先使用其中第一个非空值。

按 **Ctrl+]** 打开本地控制栏，在 `pxsh>` 后输入命令并按回车。按 Esc、Ctrl+C 或直接回车返回。控制栏不执行 Shell 展开，带空格的本地参数可用引号。

| 控制命令 | 效果 |
| --- | --- |
| `switch` | 从列表选择编号或别名 |
| `switch linux-b` | 检查连接后切换当前会话 |
| `switch -` | 返回上一个目标 |
| `list` / `status` | 查看环境列表或当前会话编号和目标 |
| `local pi` | 在 `enter` 会话中，从启动 pxsh 的本地目录运行 pi，使用严格 Bash 转发 |
| `local --path pi` | 同上，仅使用 PATH 与 SHELL 转发 |
| `back` | 关闭控制栏 |
| `send ctrl-]` | 把保留的 Ctrl+] 发送给前台程序 |
| `exit` | 结束本次 pxsh 及其持有的终端 |

在 `enter` 中切换主机时，旧 SSH 终端暂留，切回后可以继续原来的 cd、export 和进程。每个后台终端最多缓存最近 128 KiB 输出。前台 SSH 退出时会话结束，远端自行脱离终端的进程可能继续运行。

在 `use` 中可以直接启动本地程序。若已在会话内，使用控制栏切换目标。由 `run` 启动的程序退出后，pxsh 返回它的退出码。由控制栏 `local` 启动的程序退出后返回当前目标的 SSH。

## 4. 两个本地 Agent 同时工作

在两个 Linux 终端分别运行以下命令，程序名可换成已安装的本地 CLI。

```sh
pxsh run linux-a -- pi
pxsh run mac-c -- codex
```

可以在各自的控制栏切换，也可以从另一个终端操作。把示例编号替换为 `pxsh sessions` 列出的实际编号。

```sh
pxsh sessions
pxsh switch sAb1234 linux-b
pxsh switch sAb1234 -
```

- 启动本地会话和切换目标前，通过 SSH 执行 `exit 0` 检查连接。连接失败时保留旧目标，转发失败不会自动回落本地。检查不会验证远端 Bash 是否已安装。
- 已启动的 Bash 和正在执行的任务仍属于原主机。只有新建的 Bash 使用新目标。Agent 的对话上下文不会自动改变，切换系统或项目时请提醒它。
- 各次转发是独立执行。交互 SSH 里的 cd、export 和本地终端的工作目录不会自动传给下一次调用。要共享上下文，请在同一条命令内完成多步操作。
- 标准流不全是终端时，`run` 和 `use` 不启用控制栏，仍支持从外部切换。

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
