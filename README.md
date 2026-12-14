# pxsh

在 Linux 上按终端切换 SSH 主机。连接信息来自 `~/.ssh/config`，各会话独立选取目标。远端只需 SSH 服务和对应的 Shell。

| 命令 | 执行位置 | 切换行为 |
| --- | --- | --- |
| `pxsh enter linux-a` | 进入远端交互终端 | 用 **Ctrl+]** 切换主机，切回后继续原来的终端 |
| `pxsh exec linux-a 'hostname'` | 在远端执行一次，返回远端退出码 | 命令始终在指定主机执行 |
| `pxsh run linux-a -- codex` | Codex 在本机运行，后续 Bash 调用走 SSH | 保留同一个 Codex 进程，切换后新建的 Bash 发往新目标 |

例如，`pxsh run linux-a -- hostname` 输出本机名，因为 `hostname` 是直接启动的本地程序。换成 `pxsh run linux-a -- bash -c hostname` 就会输出远端主机名。

**仅转发支持的 Bash 调用。** 本地 Agent 的直接文件读写、内置工具和其他进程仍可能在本机运行。详见[工作边界](#5-工作边界)。

## 1. 安装和检查

从 [GitHub Releases](https://github.com/SunSi12138/pxsh/releases/latest) 下载与 **Linux 客户端** 架构相符的静态包。使用 `uname -m` 查看架构，x86-64 选 `x86_64`，ARM64 选 `aarch64`。同时下载 `SHA256SUMS`，在只放本次下载文件的目录中运行以下命令。

```sh
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf pxsh-*-linux-"$(uname -m)".tar.gz
cd pxsh
./pxsh doctor
install -Dm755 ./pxsh "$HOME/.local/bin/pxsh"
export PATH="$HOME/.local/bin:$PATH"
pxsh list
```

本机需要能从 PATH 找到 OpenSSH 客户端。使用 Git 克隆或 GitHub 自动生成的源码包时，请先[从源码构建](#6-从源码构建)。

`doctor` 检查私有挂载、Linux 伪终端和 ssh 程序，不连接远端。严格模式依赖 Linux 用户及挂载命名空间、可读的 /proc、可写的用户运行目录。宿主系统或容器可能限制这些功能。交互式 SSH 和单次命令不要求挂载权限。

## 2. 直接使用 SSH 配置

把现有的 `~/.ssh/config` 中的 Host 别名交给 pxsh。它不会写入该文件，也不管理密钥。示例中的域名、账号和项目路径仅为占位，请换成自己的配置。已有 Host 块可以直接复用。

```sshconfig
Host linux-a
    HostName linux.example.org
    User dev
    # pxsh-cwd /srv/app

Host windows-b
    HostName win.example.org
    User dev
    # pxsh-shell git-bash
    # pxsh-cwd /d/projects/app

Host mac-c
    HostName mac.example.org
    User dev
    # pxsh-shell bash
    # pxsh-cwd /Users/dev/project
```

- 用户、端口、IdentityFile、ProxyJump、连接复用与主机验证等由 OpenSSH 处理。默认使用系统的配置查找规则。可用 `pxsh -F /absolute/path/to/config list` 或 `pxsh -F /absolute/path/to/config enter linux-a` 指定其他配置。
- 本地列表仅收集具体的 Host 别名，包括常用 Include 文件，过滤通配符和否定项。列表不计算 Match 条件。条件 Include 里的候选也可能显示。请把通用 Include 放在第一个 Host 块之前。未列出的目标仍可用别名、主机名或 user@host 显式连接。
- 上面的两种 **注释** 是可选提示，OpenSSH 会忽略它们。只在具体 Host 块下识别，第一条生效。目录含空格可直接写。用绝对路径，避免使用 ~、环境变量或命令替换。工作目录和 Shell 在选定环境时读取。修改配置后建议重新进入会话。
- 第一次请先用普通 ssh 核对主机指纹和账号。直接 `enter` 支持 SSH 自身的交互登录。启动本地程序、切换目标和单次执行使用 BatchMode，要求公钥、ssh-agent 或可用的已认证复用连接。可用 `ssh -o BatchMode=yes linux-a true` 验证 Unix 主机。
- 交互模式在 auto 且未设目录时尊重 OpenSSH 默认登录行为。需要执行具体命令时，pxsh 传入 RemoteCommand=none 以免与命令冲突。如果已有 RemoteCommand 负责进入容器等，请为 pxsh 使用直接到达预期执行环境的 SSH 别名。

| pxsh-shell | 交互终端及命令行为 |
| --- | --- |
| auto，默认 | 交互时使用 SSH 默认登录 Shell。指定目录或执行命令时使用 Bash，适合 Linux 和 macOS |
| bash / zsh | 在远端显式启动对应的 Shell。登录 Shell 须能解析 POSIX 引号 |
| git-bash | Windows 上经 Windows PowerShell 启动默认安装路径的 Git for Windows Bash。目录形如 /d/projects/app |
| wsl | Windows 上通过 wsl.exe 在默认发行版中启动 Bash。目录形如 /mnt/d/projects/app |
| powershell / pwsh | 使用远端 powershell.exe 或 pwsh.exe，目录形如 D:\projects\app，命令须为 PowerShell 语法 |

**Windows 须显式选 Shell。** 想让发出 Bash 命令的程序直接工作，建议选择 git-bash 或 wsl。原生 PowerShell 不翻译 Bash 语法。Windows 命令采用编码传输，按默认 cmd.exe 的命令长度保守限制为 8100 个编码后字符。过长的命令会报错。PowerShell 非交互模式仅接受命令字符串，无法传入 Bash 的位置参数和脚本标准输入。Git Bash 和 WSL 入口要求远端有 Windows PowerShell。各平台的命令、路径和工具版本仍有差异。

从 renv 迁移时，已有的 `# renv-shell`、`# renv-cwd` 注释仍然有效。未设置 `PXSH_DEFAULT` 或其值为空时，会读取 `RENV_DEFAULT`。升级可执行文件前，请在原终端结束旧会话。

## 3. 终端里的操作

```sh
pxsh                      # 选择目标，设置 PXSH_DEFAULT 时直接用它
pxsh linux-a              # 等价于 pxsh enter linux-a
pxsh exec linux-a 'pwd; git status'
```

普通输入全部交给当前远程终端。**按 Ctrl+]，松开后在 pxsh> 后输入控制命令。** 此时命令由本地处理。控制栏不执行 shell 展开，带空格的本地参数可用引号。按回车提交，使用 Esc、Ctrl+C 或空行返回。

| 控制命令 | 效果 |
| --- | --- |
| switch 或 enter | 打开选择列表，输入编号或别名 |
| switch windows-b | 验证目标可用后切换当前会话 |
| switch - | 回到上一个目标 |
| list / status | 查看环境列表或当前会话编号、目标及配置目录 |
| local pi | 在启动 pxsh 的 Linux 目录中启动本地 pi，使用严格 Bash 转发 |
| local --path pi | 显式使用仅 PATH 和 SHELL 的兼容模式 |
| back | 关闭控制栏 |
| send ctrl-] | 把保留的 Ctrl+] 发送给前台程序 |
| exit | 结束本次 pxsh 及它持有的终端 |

在 SSH 提示符直接输入 exit 会退出该前台 SSH，连同本次 pxsh 会话一起结束。切换到其他主机时旧 SSH 终端暂留，切回后可继续原来的 cd、export 和进程。每个后台终端最多缓存最近 128 KiB 输出。关闭会话会断开这些终端，远端自行脱离终端的进程可能继续运行。

## 4. 两个本地 Agent 同时工作

在两个 Linux 终端分别运行以下命令，程序名可换成已安装的本地 CLI。

```sh
pxsh run linux-a -- pi
pxsh run windows-b -- codex
```

也可以先 `pxsh linux-a`，再用 **Ctrl+]** 输入 `local pi`。只有通过本地控制栏或 `pxsh run` 启动的 CLI 才留在 Linux 客户端。在 SSH 提示符直接输入 pi 会在远端启动 pi。

切换时最好等 Agent 完成当前一轮工作。同一会话可以用 **Ctrl+]** 输入 `switch mac-c`。另一个终端可执行以下命令，将示意编号换成真实编号。

```sh
pxsh sessions
pxsh switch sAb1234 mac-c
pxsh switch sAb1234 -
```

- 切换先检查 SSH、目标 Shell 和起始目录。失败时旧目标仍有效，不会回落本地。已启动的 Bash、已经打开的终端和正在执行的任务仍属于原主机。新建的 Bash 在下一次调用时读取新目标。Agent 的对话上下文不会自动改变，请在切换系统、项目或路径时提醒它。
- 独立的 Bash 命令从目标的 pxsh-cwd 或登录目录开始。交互 SSH 里临时执行的 cd、export 不会传给另一个 Bash。要让多步操作共享上下文，请在同一条命令中运行。
- 由控制栏启动的程序退出后返回当前目标的 SSH。由 run 启动的程序退出后，pxsh 返回它的退出码。run 的标准流不是终端时不启用控制栏，仍支持从外部切换。
- 使用 `pxsh run linux-a -- /bin/bash -c 'hostname; pwd'` 可以直接检查绝对路径转发。若本机禁用了用户命名空间，程序会报错并停止。显式选用 `pxsh run --path linux-a -- pi` 时，只有经 PATH 查找 bash 或遵守 SHELL 设置的程序会被接管，写死 /bin/bash 的调用仍然在本机。

## 5. 工作边界

**只覆盖 Bash 入口。** 严格模式对本地程序的私有挂载视图映射 /bin/bash 和 /usr/bin/bash，并设置会话的 PATH 与 SHELL。用户主机的系统 Bash 保持原样。CLI 本身留在本地，使用原有本地文件和账号权限。该设计不提供文件隔离。

- 支持 Bash 常见的 -c、-lc、-l -c、-s、交互式调用和位置参数。不会上传本地脚本文件。不支持的调用会报错。顶层 CLI 兼容常见的无参数 Bash shebang，但多级 Bash 包装脚本及依赖绝对 Bash 路径的 SSH 辅助程序仍可能不兼容。
- 程序直接访问文件系统、直接启动 Git 或 Python、调用独立的 sh/zsh、MCP、工具插件、已经运行的共享服务，均可能留在本机。对于需要读写代码的 Agent，先核验自己的命令及文件工具分别操作哪台机器。没有接管 harness 的文件工具。由命令转发器启动的远程 Bash 内部的子命令自然在远端运行。
- 子进程需要继承 PXSH_SESSION_DIR。若程序主动清空环境或另外创建隔离文件系统，转发可能失败。严格模式不会自动降级到 PATH 模式。
- 会话记录在 `$XDG_RUNTIME_DIR/pxsh` 的私有子目录，不可用时使用用户缓存目录。记录目标、Shell、初始目录和配置文件路径。每次切换原子替换会话记录。正常退出自动清理，异常遗留的失效记录不参与 sessions 列表。连接复用遵循用户自己的 OpenSSH 配置。
- 运行时无需 Rust 环境，不修改系统 Bash 或 SSH 配置。使用自己信任的本地 CLI、SSH 配置及远端主机。

## 6. 从源码构建

需要 Linux、Rust 1.89 或更高版本、Cargo 和 make。默认构建使用 musl 静态链接，唯一外部 crate 是 `libc`。测试还需要 Python 3、Bash 和 Linux PTY。

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
make
make test
make install
```

默认安装到 `~/.local/bin`，可用 `make install PREFIX=/usr/local` 更改。若要在 x86-64 主机上交叉编译 ARM64 版本，可以执行以下命令。

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --locked --release --target aarch64-unknown-linux-musl
```

测试使用临时 SSH 配置、模拟服务器和真实 Linux PTY，不会向外部主机发起连接。内核禁止创建用户命名空间时，严格模式测试显示为跳过。Windows 测试验证参数封装与编码。在实际主机上可先用 `pxsh exec HOST 'hostname'` 和 `pxsh HOST` 检查连接与 Shell。

推送与 Cargo.toml 版本匹配的 `vX.Y.Z` 标签后，GitHub Actions 验证 Linux x86-64 与 ARM64 构建，在 x86-64 上运行集成测试，并将两个安装包和 SHA-256 校验文件发布到同一版本。
