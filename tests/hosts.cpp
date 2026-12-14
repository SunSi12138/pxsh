#include "../hosts.hpp"

#include <cassert>
#include <filesystem>
#include <iostream>

namespace fs = std::filesystem;
using pxsh::Hosts;

template<class Func> void rejects(Func f) {
    try {
        f();
    } catch (const std::runtime_error&) {
        return;
    }
    throw std::runtime_error("expected rejection");
}

int main() {
    char dir[] = "pxsh-hosts.XXXXXX";
    if (!mkdtemp(dir)) throw std::runtime_error("mkdtemp");
    const auto home = fs::absolute(dir);
    struct Cleanup {
        fs::path path;
        ~Cleanup() { fs::remove_all(path); }
    } cleanup{home};
    if (setenv("HOME", home.c_str(), 1)) throw std::runtime_error("setenv");
    const auto config = home / "external.conf";
    const auto ssh = home / ".ssh";
    fs::create_directories(ssh / "project hosts");
    assert(Hosts("").list().empty());
    assert(Hosts(config).list().empty());

    std::ofstream(config) << R"(
        # pxsh-shell zsh
        Include "project hosts/*.conf" ~/.ssh/*.extra
        Host "alpha"  alias  !private  *.org  test?  [a-z]  # a comment
            # pxsh-shell bash
            # pxsh-cwd /srv/项目 A
        Host *
            # pxsh-shell pwsh
        Host beta
        Match all
            # pxsh-cwd /not-a-default
        Host=alias
            # pxsh-shell pwsh
    )";
    std::ofstream(ssh / "project hosts" / "a.conf") << R"(
        hOsT = windows
            # pxsh-shell git-bash
            # pxsh-cwd "D:\My Project"
        Include "${HOME}/external.conf"
    )";
    std::ofstream(ssh / "project hosts" / "b.conf") << "Host mac\r\n  # pxsh-shell zsh\r\n";
    std::ofstream(ssh / "site.extra") << "Host alpha\n  # pxsh-shell wsl\n";
    const Hosts db(config);
    auto all = db.list();
    assert(all.size() == 5 && all[0].host == "windows" && all[1].host == "mac");
    assert(all[0].shell == "git-bash" && all[0].cwd == R"(D:\My Project)");
    assert(all[1].shell == "zsh");
    assert(all[2].host == "alpha" && all[2].shell == "wsl");
    assert(all[3].host == "alias" && all[3].shell == "bash" && all[3].cwd == "/srv/项目 A");
    assert(all[4].host == "beta" && all[4].shell == "auto" && all[4].cwd.empty());
    assert(db.get("alice@windows").host == "alice@windows");
    assert(db.get("alice@windows").shell == "git-bash");
    assert(db.get("user@mail.anywhere").shell == "auto");
    assert(db.get("::1").host == "::1");
    for (auto s : {"", "-o", "a@-host", "hi@", "@a", "a@b@c", "a\nb", "name;bad",
            "a b", "a*bc", "x$(cmd)", "/path", "a'b"})
        rejects([&] { db.get(s); });

    std::ofstream(config) << "Host windows\n  # pxsh-shell bad\n";
    rejects([&] { Hosts invalid(config); });
    std::ofstream(config) << "Host server\n  # pxsh-cwd /home/a\007\n";
    rejects([&] { Hosts invalid(config); });
    std::ofstream(config) << "Host legacy\n  # renv-shell wsl\n  # renv-cwd /mnt/d/test\n";
    const auto legacy = Hosts(config).get("legacy");
    assert(legacy.shell == "wsl" && legacy.cwd == "/mnt/d/test");
    std::cout << "hosts: OK\n";
}
