#pragma once

#include "types.hpp"

#include <algorithm>
#include <cstdlib>
#include <fstream>
#include <glob.h>
#include <map>
#include <set>
#include <sys/stat.h>

namespace pxsh {

// 本地只发现 Host 名称和 pxsh 注释，连接参数及 Match 规则全部交给 ssh。
class Hosts {
    std::map<std::string, Target> targets;
    std::vector<std::string> order;
    std::set<std::pair<dev_t, ino_t>> visited;
    std::string home;

    static std::string trim(const std::string& s) {
        auto first = s.find_first_not_of(" \t\r");
        return first == std::string::npos ? "" :
            s.substr(first, s.find_last_not_of(" \t\r") - first + 1);
    }

    static bool valid(const std::string& s) {
        // 不把选项、通配符、控制字符或 shell 元字符当成目标名称。
        auto at = s.find('@');
        if (s.empty() || s.front() == '-' || at == 0 || at != s.rfind('@')) return false;
        auto start = at == std::string::npos ? 0 : at + 1;
        if (start == s.size() || s[start] == '-') return false;
        return s.find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
                                   "0123456789._+@:-") == std::string::npos;
    }

    // 仅 Host 和 Include 需要拆分多参数，注释里的 Windows 路径原样保留。
    static std::vector<std::string> words(const std::string& s) {
        std::vector<std::string> out;
        std::string field;
        char quote = 0;
        for (size_t i = 0; i < s.size(); ++i) {
            char c = s[i];
            if (c == '\\' && i + 1 < s.size()) field += s[++i];
            else if (quote) {
                if (c == quote) quote = 0;
                else field += c;
            } else if (c == '"' || c == '\'') quote = c;
            else if (c == '#' && field.empty()) break;
            else if (c == ' ' || c == '\t') {
                if (!field.empty()) out.push_back(field);
                field.clear();
            } else field += c;
        }
        if (!quote && !field.empty()) out.push_back(field);
        return out;
    }

    void include(std::string path, unsigned depth) {
        if (path[0] != '/') {
            if (home.empty()) return;
            if (path.compare(0, 2, "~/") == 0) path = home + path.substr(1);
            else if (path.compare(0, 8, "${HOME}/") == 0) path = home + path.substr(7);
            else path = home + "/.ssh/" + path;
        }
        struct Matches {
            glob_t data{};
            ~Matches() { globfree(&data); }
        } matches;
        if (glob(path.c_str(), 0, nullptr, &matches.data) == 0)
            for (size_t i = 0; i < matches.data.gl_pathc; ++i)
                read(matches.data.gl_pathv[i], depth + 1);
    }

    void read(const std::string& path, unsigned depth) {
        struct stat info{};
        if (depth > 16 || stat(path.c_str(), &info) || !S_ISREG(info.st_mode) ||
            !visited.emplace(info.st_dev, info.st_ino).second) return;
        std::ifstream in(path);
        std::vector<Target*> active;
        std::string line;
        while (std::getline(in, line)) {
            line = trim(line);
            if (line.empty()) continue;
            const bool comment = line.front() == '#';
            if (comment) line = trim(line.substr(1));
            auto sep = line.find_first_of(" \t=");
            auto key = line.substr(0, sep);
            for (char& c : key)
                if (c >= 'A' && c <= 'Z') c += 'a' - 'A';
            auto value = sep == std::string::npos ? "" : trim(line.substr(sep));
            if (!value.empty() && value.front() == '=') value = trim(value.substr(1));

            if (comment) {
                if (key == "renv-shell") key = "pxsh-shell";
                if (key == "renv-cwd") key = "pxsh-cwd";
                if (active.empty() || (key != "pxsh-shell" && key != "pxsh-cwd")) continue;
                if (value.size() >= 2 && (value[0] == '"' || value[0] == '\'') &&
                    value.front() == value.back()) value = value.substr(1, value.size()-2);
                if (value.empty() || std::any_of(value.begin(), value.end(),
                        [](unsigned char c) { return c < 32 || c == 127; }))
                    throw std::runtime_error(path + ": 无效的 " + key);
                if (key == "pxsh-shell" && value != "auto" && value != "bash" &&
                    value != "zsh" && value != "powershell" && value != "pwsh" &&
                    value != "git-bash" && value != "wsl")
                    throw std::runtime_error(path + ": 不支持的 pxsh-shell");
                for (auto* t : active) {
                    auto& dest = key == "pxsh-shell" ? t->shell : t->cwd;
                    if (dest.empty()) dest = value;
                }
            } else if (key == "host") {
                active.clear();
                for (const auto& name : words(value)) {
                    if (!valid(name)) continue;
                    auto it = targets.emplace(name, Target{name, "", ""});
                    if (it.second) order.push_back(name);
                    active.push_back(&it.first->second);
                }
            } else if (key == "match") active.clear();
            else if (key == "include") {
                for (auto name : words(value)) include(name, depth);
            }
        }
    }

public:
    explicit Hosts(const std::string& filename) {
        if (const char* h = std::getenv("HOME")) home = h;
        if (!filename.empty()) read(filename, 0);
    }

    std::vector<Target> list() const {
        std::vector<Target> result;
        for (const auto& name : order) result.push_back(get(name));
        return result;
    }

    Target get(const std::string& name) const {
        if (!valid(name)) throw std::runtime_error("无效的 SSH 目标，请使用 Host 别名或 user@host");
        auto it = targets.find(name);
        auto at = name.find('@');
        if (it == targets.end() && at != std::string::npos) it = targets.find(name.substr(at+1));
        if (it == targets.end()) return {name, "auto", ""};
        const auto& t = it->second;
        return {name, t.shell.empty() ? "auto" : t.shell, t.cwd};
    }
};
} // namespace pxsh
