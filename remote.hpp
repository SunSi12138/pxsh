#pragma once
#include "types.hpp"

namespace pxsh {
namespace remote_detail {
using Args = std::vector<std::string>;

// OpenSSH 的远端命令由登录 shell 再解析一遍，逐参数做 POSIX 单引号引用。
inline std::string quote(const std::string &s) {
    std::string out = "'";
    for (char c : s) {
        if (c == '\'') out += "'\\''";
        else out += c;
    }
    return out + "'";
}

struct Request {
    bool login = false, noProfile = false, noRc = false, hasCommand = false;
    std::string command;
    Args args;
};

inline Request parse(const Args &args, bool interactive) {
    Request req;
    for (size_t i = 0; i < args.size(); ++i) {
        const auto &arg = args[i];
        if (arg == "--noprofile") req.noProfile = true;
        else if (arg == "--norc") req.noRc = true;
        else if (arg == "-l" || arg == "--login") req.login = true;
        else if (interactive && (arg == "-i" || arg == "-li" || arg == "-il")) {
            if (arg != "-i") req.login = true;
        } else if (!interactive && (arg == "-c" || arg == "-lc" || arg == "-cl" || arg == "-s")) {
            req.hasCommand = arg != "-s";
            if (arg.size() == 3) req.login = true;
            ++i;
            if (i < args.size() && args[i] == "--") ++i;
            if (req.hasCommand) {
                if (i == args.size()) throw std::runtime_error("缺少 -c 后的命令");
                req.command = args[i++];
            }
            req.args.assign(args.begin() + i, args.end());
            break;
        } else {
            throw std::runtime_error("仅支持交互 Shell、-c、-lc、-l -c 和标准输入，不能直接运行本地脚本");
        }
    }
    return req;
}

inline Args posixArgs(const Target &t, const Request &req, bool interactive) {
    const bool zsh = t.shell == "zsh";
    const std::string name = zsh ? "zsh" : "bash";
    Args args{name};
    if (zsh) {
        if (req.noProfile || req.noRc) args.emplace_back("-f");
    } else {
        if (req.noProfile) args.emplace_back("--noprofile");
        if (req.noRc) args.emplace_back("--norc");
    }
    if (req.login) args.emplace_back("-l");
    std::string cd;
    if (!t.cwd.empty()) {
        if (t.cwd.front() != '/') throw std::runtime_error("Bash/Zsh 目录必须为远端绝对路径");
        cd = "builtin cd -- " + quote(t.cwd) + " || exit 72\n";
    }
    if (req.hasCommand) {
        args.insert(args.end(), {"-c", "--", cd + req.command});
    } else {
        args.push_back(interactive ? "-i" : "-s");
        if (!interactive) args.emplace_back("--");
        // 先由外层 Shell 切换目录，再原样交出 stdin 和终端。
        if (!cd.empty()) args.insert(args.begin(), {name, "-c", cd + "exec \"$@\"", "pxsh"});
    }
    args.insert(args.end(), req.args.begin(), req.args.end());
    return args;
}

inline std::string base64(const std::string &in) {
    static constexpr char alphabet[] =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    unsigned int value = 0, bits = 0;
    std::string out;
    for (unsigned char byte : in) {
        value = (value << 8) | byte;
        bits += 8;
        while (bits >= 6) {
            bits -= 6;
            out += alphabet[(value >> bits) & 63];
        }
    }
    if (bits) out += alphabet[(value << (6 - bits)) & 63];
    while (out.size() % 4) out += '=';
    return out;
}

// 由 Windows 原生进程接收的 argv。引号前及末尾的反斜杠需要加倍。
inline std::string windowsArg(const std::string &s) {
    std::string out = "\"";
    size_t slashes = 0;
    for (char c : s) {
        if (c == '\\') { ++slashes; continue; }
        out.append(c == '"' ? slashes * 2 + 1 : slashes, '\\');
        out += c;
        slashes = 0;
    }
    out.append(slashes * 2, '\\');
    return out + '"';
}

// 用户输入始终作为 UTF-8 数据传输，PowerShell 启动代码只含 ASCII。
inline std::string psString(const std::string &s) {
    return "([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('" + base64(s) + "')))";
}

inline std::string windowsCommand(const Target &t, const Request &req, bool interactive) {
    const bool posix = t.shell == "git-bash" || t.shell == "wsl";
    std::string launcher = t.shell == "pwsh" ? "pwsh.exe" : "powershell.exe";
    launcher += " -NoLogo";
    std::string script;
    if (posix) {
        // 让子进程直接继承 SSH 的三个标准流，不让 PowerShell 逐行重编码输出。
        auto args = posixArgs(t, req, interactive);
        const bool wsl = t.shell == "wsl";
        if (wsl) args.insert(args.begin(), "--exec");
        else args.erase(args.begin());
        std::string line;
        for (const auto &arg : args) {
            if (!line.empty()) line += ' ';
            line += windowsArg(arg);
        }
        launcher += " -NoProfile";
        script = "$ErrorActionPreference='Stop'\n"
                 "$s=[Diagnostics.ProcessStartInfo]::new()\n"
                 "$s.UseShellExecute=$false\n";
        script += wsl ? "$s.FileName='wsl.exe'\n"
                      : "$s.FileName=$env:ProgramFiles+'\\Git\\bin\\bash.exe'\n";
        script += "$s.Arguments=" + psString(line) + "\n"
                  "$p=[Diagnostics.Process]::Start($s)\n"
                  "$p.WaitForExit()\nexit $p.ExitCode";
    } else {
        if (!interactive && (!req.hasCommand || !req.args.empty()))
            throw std::runtime_error("PowerShell 仅接受 -c 或 -lc 命令文本，不支持 Bash 位置参数或 -s");
        if (req.noRc || req.noProfile || (!interactive && !req.login)) launcher += " -NoProfile";
        if (interactive && t.cwd.empty()) return launcher;
        launcher += interactive ? " -NoExit" : " -NonInteractive";
        if (!t.cwd.empty())
            script += "try {Set-Location -LiteralPath " + psString(t.cwd)
                   + " -ErrorAction Stop} catch {Write-Error $_\nexit 72}\n";
        if (!interactive) {
            script += "& ([ScriptBlock]::Create(" + psString(req.command) + "))\n"
                      "if ($?) {exit 0}\nif ($LASTEXITCODE) {exit $LASTEXITCODE}\nexit 1";
        }
    }
    std::string wide;
    for (char c : script) { wide += c; wide += '\0'; }
    auto command = launcher + " -OutputFormat Text -EncodedCommand " + base64(wide);
    if (command.size() > 8100) throw std::runtime_error("远程 Windows 命令超出 cmd.exe 长度限制，请拆分执行");
    return command;
}
} // namespace remote_detail

inline std::string remoteCommand(const Target &t, const std::vector<std::string> &bashArgs,
                                 bool interactive) {
    using namespace remote_detail;
    if (interactive && t.shell == "auto" && t.cwd.empty() && bashArgs.empty()) return {};
    const auto req = parse(bashArgs, interactive);
    if (t.shell == "git-bash" || t.shell == "wsl" || t.shell == "powershell" || t.shell == "pwsh")
        return windowsCommand(t, req, interactive);
    if (t.shell != "auto" && t.shell != "bash" && t.shell != "zsh")
        throw std::runtime_error("未知远程 Shell，请使用 auto/bash/zsh/git-bash/wsl/powershell/pwsh");
    std::string line = "exec";
    for (const auto &arg : posixArgs(t, req, interactive))
        line += " " + quote(arg);
    return line;
}

inline std::string probeCommand(const Target &t) {
    return remoteCommand(t, {"-c", "exit 0"}, false);
}
} // namespace pxsh
