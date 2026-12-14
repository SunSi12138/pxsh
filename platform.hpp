#pragma once
#include "types.hpp"
#include <algorithm>
#include <cerrno>
#include <cstring>
#include <csignal>
#include <cstdlib>
#include <filesystem>
#include <iostream>
#include <fstream>
#include <sstream>
#include <fcntl.h>
#include <unistd.h>
#include <termios.h>
#include <pty.h>
#include <sched.h>
#include <sys/prctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <poll.h>
#include <linux/capability.h>
#include <sys/syscall.h>

namespace pxsh {
namespace fs = std::filesystem;
using Args = std::vector<std::string>;
using std::string;
using std::runtime_error;

[[noreturn]] inline void fault(const string& message) {
    int error = errno;
    throw runtime_error(message + ": " + strerror(error));
}
inline string env(const char* key) {
    auto value=getenv(key);
    return value ? value : "";
}
inline void put(const string& key, const string& value) {
    if (setenv(key.c_str(), value.c_str(), 1) < 0) fault(key);
}
inline bool sendAll(int fd, const string& data) {
    size_t offset = 0;
    while (offset < data.size()) {
        ssize_t n = write(fd, data.data()+offset, data.size()-offset);
        if (n<0 && errno==EINTR) continue;
        if (n<=0) return false;
        offset += size_t(n);
    }
    return true;
}
inline int exitCode(int st) {
    return WIFEXITED(st) ? WEXITSTATUS(st) : WIFSIGNALED(st) ? 128+WTERMSIG(st) : 1;
}
[[noreturn]] inline void launch(const Args& args) {
    if (args.empty()) throw runtime_error("缺少程序名");
    std::vector<char*> v;
    for (auto& s : args) v.push_back(const_cast<char*>(s.c_str()));
    v.push_back(nullptr);
    execvp(v[0],v.data());
    fault("无法启动 " + args[0]);
}
inline string runtimeRoot() {
    string base=env("XDG_RUNTIME_DIR");
    if (base.empty() || base[0]!='/' || access(base.c_str(),W_OK|X_OK)!=0) {
        base=env("HOME");
        if (base.empty() || base[0]!='/') throw runtime_error("HOME 未设置为绝对路径");
        auto cache=env("XDG_CACHE_HOME");
        base=(!cache.empty() && cache[0]=='/') ? cache : base+"/.cache";
        fs::create_directories(base);
    }
    string dir=base+"/pxsh";
    if (mkdir(dir.c_str(),0700)<0 && errno!=EEXIST) fault(dir);
    struct stat st{};
    if (lstat(dir.c_str(),&st) || !S_ISDIR(st.st_mode) || st.st_uid!=geteuid() || (st.st_mode&077))
        throw runtime_error("会话目录须由自己持有且权限为 0700: "+dir);
    return dir;
}
struct Runtime {
    string dir, id;
    Runtime() {
        dir=runtimeRoot()+"/sXXXXXX";
        if (!mkdtemp(dir.data())) fault("创建会话目录");
        id=fs::path(dir).filename().string();
    }
    void prepare() {
        if (mkdir((dir+"/bin").c_str(),0700)<0) fault("创建会话命令目录");
        fs::create_symlink(fs::read_symlink("/proc/self/exe"),dir+"/bin/bash");
    }
    ~Runtime() {
        std::error_code ignored;
        fs::remove_all(dir,ignored);
    }
};
inline void procWrite(const string& item, const string& text) {
    string file="/proc/self/"+item;
    int fd=open(file.c_str(),O_WRONLY|O_CLOEXEC);
    if (fd<0) fault(file);
    bool ok=sendAll(fd,text);
    close(fd);
    if (!ok) fault(file);
}
// Only in the freshly forked local client. Preserve numeric user/group IDs.
// No mounts take place unless both private namespaces have been established.
inline void privateBash(const string& localBash="") {
    const auto executable=fs::read_symlink("/proc/self/exe");
    string uid=std::to_string(getuid()), gid=std::to_string(getgid());
    if (unshare(CLONE_NEWUSER|CLONE_NEWNS)<0) fault("创建私有用户和挂载命名空间");
    procWrite("setgroups","deny");
    procWrite("uid_map",uid+" "+uid+" 1\n");
    procWrite("gid_map",gid+" "+gid+" 1\n");
    if (mount(nullptr,"/",nullptr,MS_REC|MS_PRIVATE,nullptr)) fault("设置私有挂载");
    // The local CLI may itself be a Bash launcher. Keep its interpreter available
    // in the private namespace, independently of the command shell entry points.
    if (!localBash.empty()) {
        const char* src=access("/bin/bash",X_OK)==0?"/bin/bash":"/usr/bin/bash";
        if (mount(src,localBash.c_str(),nullptr,MS_BIND,nullptr)) fault("保留本地 Bash");
    }
    int count = 0;
    for (auto path : {"/bin/bash","/usr/bin/bash"}) {
        if (access(path,F_OK)) continue;
        if (fs::equivalent(path,"/proc/self/exe")) { ++count; continue; }
        if (mount(executable.c_str(),path,nullptr,MS_BIND,nullptr)) fault(string("私有 Bash 入口 ")+path);
        if (!fs::equivalent(path,"/proc/self/exe")) throw runtime_error("无法验证私有 Bash 入口");
        ++count;
    }
    if (!count) throw runtime_error("系统没有标准 Bash 路径");
    if (prctl(PR_SET_NO_NEW_PRIVS,1,0,0,0)<0) fault("no_new_privs");
    __user_cap_header_struct header{_LINUX_CAPABILITY_VERSION_3,0};
    __user_cap_data_struct empty[2]{};
    if (syscall(SYS_capset,&header,empty)) fault("清除临时命名空间能力");
}

inline Args configureAgent(const Runtime& run, bool pathOnly, const Args& argv) {
    Args a=argv;
    if (a.empty() || a[0].empty()) throw runtime_error("缺少本地程序");
    string program=a[0];
    if (program.find('/')==string::npos) {
        std::istringstream paths(env("PATH"));
        string folder;
        while (std::getline(paths,folder,':')) {
            auto path=(folder.empty()?".":folder)+"/"+a[0];
            if (!access(path.c_str(),X_OK)) { program=path; break; }
        }
    }
    string firstLine;
    if (fs::is_regular_file(program) && !access(program.c_str(),X_OK)) {
        std::ifstream in(program);
        char line[256]{};
        in.getline(line,sizeof(line));
        firstLine=line;
    }
    const auto bin=run.dir+"/bin";
    put("PXSH_SESSION",run.id);
    put("PXSH_SESSION_DIR",run.dir);
    put("SHELL",bin+"/bash");
    put("PATH",bin+":"+env("PATH"));
    string localBash=access("/bin/bash",X_OK)==0?"/bin/bash":"/usr/bin/bash";
    if (!pathOnly) {
        localBash=run.dir+"/original-bash";
        int file=open(localBash.c_str(),O_CREAT|O_CLOEXEC|O_WRONLY|O_NOFOLLOW,0600);
        if (file<0) fault("创建本地 Bash 占位文件");
        close(file);
        try { privateBash(localBash); }
        catch (const std::exception& e) {
            throw runtime_error(string(e.what())+"。已停止。仅需 PATH 模式时可显式指定 --path，绝对路径将不受支持");
        }
    }
    if (firstLine=="#!/bin/bash" || firstLine=="#!/usr/bin/bash" || firstLine=="#!/usr/bin/env bash") {
        a[0]=program;
        a.insert(a.begin(),{localBash,"--"});
    }
    return a;
}
inline volatile sig_atomic_t stopFlag=0, resized=0;
inline void handler(int sig) {
    if (sig==SIGWINCH) resized=1;
    else stopFlag=sig;
}
inline void signals(bool reset=false) {
    struct sigaction sa{};
    sigemptyset(&sa.sa_mask);
    sa.sa_handler=reset? SIG_DFL:handler;
    for (int s : {SIGWINCH,SIGHUP,SIGINT,SIGTERM,SIGQUIT}) sigaction(s,&sa,nullptr);
    signal(SIGPIPE,reset ? SIG_DFL : SIG_IGN);
}
struct Terminal {
    bool enabled=false;
    termios original{};
    winsize size{};
    void resize() {
        if (enabled) ioctl(0,TIOCGWINSZ,&size);
    }
    void begin() {
        if (tcgetattr(0,&original)) fault("读取终端");
        termios raw=original;
        cfmakeraw(&raw);
        if (tcsetattr(0,TCSANOW,&raw)) fault("设置终端");
        enabled=true;
        resize();
    }
    ~Terminal() {
        if (enabled) tcsetattr(0,TCSANOW,&original);
    }
};
inline void hangup(pid_t pid, int fd) {
    if (fd>=0) close(fd);
    if (pid<=0) return;
    auto finished = [pid]() {
        auto child=waitpid(pid,nullptr,WNOHANG);
        return child==pid || (child<0 && errno==ECHILD);
    };
    if (finished()) return;
    kill(pid,SIGHUP);
    for (int n=0;n<25;++n) {
        if (finished()) return;
        usleep(10000);
    }
    kill(pid,SIGKILL);
    while (waitpid(pid,nullptr,0)<0 && errno==EINTR) {}
}
} // namespace pxsh
