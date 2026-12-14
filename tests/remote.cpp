// 模拟 SSH 服务端的 shell -c，不发网络请求。
#include "../remote.hpp"
#include <cassert>
#include <cstdlib>
#include <filesystem>
#include <iostream>
#include <sys/wait.h>
#include <unistd.h>

namespace fs = std::filesystem;
using namespace pxsh;

static int run(const Target &t, const std::vector<std::string> &args,
               const std::string &input = "") {
    auto command = remoteCommand(t, args, false);
    int p[2];
    if (pipe(p)) std::abort();
    auto pid = fork();
    if (pid < 0) std::abort();
    if (!pid) {
        close(p[1]);
        if (dup2(p[0], 0) < 0) _exit(125);
        close(p[0]);
        execl("/bin/sh", "sh", "-c", command.c_str(), static_cast<char*>(nullptr));
        _exit(126);
    }
    close(p[0]);
    if (!input.empty() && write(p[1], input.data(), input.size()) != ssize_t(input.size()))
        std::abort();
    close(p[1]);
    int status = 0;
    if (waitpid(pid, &status, 0) < 0 || !WIFEXITED(status)) std::abort();
    return WEXITSTATUS(status);
}

static bool rejects(const std::string &shell, const std::vector<std::string> &args) {
    try { remoteCommand({"dev", shell, ""}, args, false); }
    catch (const std::runtime_error &) { return true; }
    return false;
}

int main() {
    const fs::path root = fs::current_path();
    auto path = root / ("test-" + std::to_string(getpid()) + " 你好 ' $HOME $(uname)");
    if (!fs::create_directory(path)) return 1;
    for (const auto &shell : {"bash", "zsh"}) {
        if (std::string(shell) == "zsh" && access("/usr/bin/zsh", X_OK)) continue;
        Target t{"dev", shell, path.string()};
        assert(run(t, {"-c", "[[ $PWD == \"$1\" && $0 == abc && $2 == '' ]]",
                       "abc", t.cwd, ""}) == 0);
        assert(run(t, {"-c", "read -r line; [[ $line == \"$1\" ]]",
                       "r", "'$PATH\""}, "'$PATH\"\n") == 0);
        assert(run(t, {"--noprofile","--norc","-lc", "exit 39"}) == 39);
        assert(run(t, {"--noprofile","--norc","-l", "-c", "exit 38"}) == 38);
        assert(run(t, {"-s", "--", t.cwd}, "[[ $1 == \"$PWD\" ]] || exit 1\nexit 37\n") == 37);
        assert(run(t, {}, "exit 27\n") == 27);
        t.cwd += "/does-not-exist";
        assert(run(t, {"-c", "true; exit 0"}) == 72);
    }
    fs::remove(path);
    assert(remoteCommand({"dev","auto",""}, {}, true).empty());
    assert(rejects("invalid", {"-c","true"}));
    assert(rejects("bash", {"-c"}));
    assert(rejects("bash", {"local_script.sh"}));
    assert(rejects("powershell", {"-c","pwd","arg"}));
    assert(rejects("pwsh", {"-c",std::string(9000,'a')}));
    using namespace pxsh::remote_detail;
    assert(base64("") == "" && base64("a") == "YQ==" && base64("hello") == "aGVsbG8=");
    assert(windowsArg("") == "\"\"");
    assert(windowsArg("a b\\") == "\"a b\\\\\"");
    assert(windowsArg("a\"b") == "\"a\\\"b\"");
    for (const auto &shell : {"powershell", "pwsh", "git-bash", "wsl"}) {
        Target t{"windows", shell, "/d/project"};
        for (auto &line : {remoteCommand(t, {"-c","'$HOME'; $(hello) 你好"}, false),
                           remoteCommand(t, {}, true), probeCommand(t)}) {
            const std::string key = " -EncodedCommand ";
            auto start = line.find(key);
            assert(start != std::string::npos);
            assert(line.find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
                                          "0123456789+/=", start + key.size()) == std::string::npos);
        }
    }
    std::cout << "remote command tests passed\n";
}
