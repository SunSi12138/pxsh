#include "session.hpp"

namespace pxsh {
constexpr auto help = R"(pxsh 0.1.1  ·  Linux SSH 会话切换
  pxsh [enter] [HOST]                   进入远程终端，省略 HOST 时选取环境
  pxsh list                              列出 SSH 配置中的具体 Host
  pxsh exec HOST 'COMMAND'               在远端执行单条命令，保留标准流和退出码
  pxsh run [--path] HOST -- PROGRAM ...  在本机启动程序，让新 Bash 调用走 SSH
  pxsh sessions                          查看本用户的活动会话
  pxsh switch SESSION HOST               从另一终端切换，HOST 为 - 时返回上一个
  pxsh doctor                            检查严格模式与终端依赖，不连接远端

全局选项 -F FILE 使用指定的 OpenSSH 配置。默认 ~/.ssh/config。
在 Host 块可选填 # pxsh-shell git-bash 和 # pxsh-cwd /d/project。
按 Ctrl+] 打开本地控制栏，输入 switch、switch -、status、local PROGRAM、exit。
默认 run 为私有 Bash 挂载。--path 只覆盖 PATH 与 SHELL，绝对路径仍在本机。
只转发覆盖到的 Bash 调用。本地程序直接读写文件和其他进程调用仍在本机。
)";

inline string choose(const Config& cfg) {
    auto hosts=cfg.hosts().list();
    if (auto host=env("PXSH_DEFAULT"); !host.empty()) return host;
    if (auto host=env("RENV_DEFAULT"); !host.empty()) return host;
    if (!isatty(0)) throw runtime_error("请指定目标 Host");
    std::cerr<<inventory(cfg,true)<<"选择目标 (序号或名称)> ";
    string s;
    if (!std::getline(std::cin,s) || s.empty()) throw runtime_error("未选择目标");
    if (s.find_first_not_of("0123456789")==string::npos) {
        size_t i=std::stoul(s);
        if (i<1 || i>hosts.size()) throw runtime_error("无效序号");
        return hosts[i-1].host;
    }
    return s;
}
inline bool interactiveArgs(const Args& a) {
    for (auto& s:a) {
        if (s=="-i" || s=="-li" || s=="-il") return true;
        if (s=="-c" || s=="-lc" || s=="-cl" || s=="-s") return false;
    }
    return isatty(0) && isatty(2);
}
[[noreturn]] inline void forward(const Args& a) {
    const string dir=env("PXSH_SESSION_DIR");
    if (dir.empty()) throw runtime_error("没有活动会话，拒绝在本机执行");
    State state=State::load(dir);
    bool tty=interactiveArgs(a);
    auto command=remoteCommand(state.current,a,tty);
    // Keep our PATH shim out of ssh and its local helpers.
    const string prefix=dir+"/bin:";
    auto path=env("PATH");
    if (path.rfind(prefix,0)==0) put("PATH",path.substr(prefix.size()));
    unsetenv("PXSH_SESSION_DIR");
    unsetenv("PXSH_SESSION");
    put("SHELL",access((dir+"/original-bash").c_str(),X_OK)==0 ? dir+"/original-bash" : "/bin/sh");
    launch(Config{state.file}.ssh(state.current,command,tty,true));
}
inline int doctor() {
    auto p=fork();
    if (p<0) fault("fork");
    if (!p) {
        try { privateBash(); _exit(0); }
        catch (const std::exception& e) { std::cerr<<"严格模式不可用: "<<e.what()<<"\n"; _exit(1); }
    }
    int st=0;
    if (waitpid(p,&st,0)!=p) fault("waitpid");
    bool ok=exitCode(st)==0;
    if (ok) std::cout<<"[OK] 私有挂载与 Bash 路径\n";
    int master,slave;
    if (openpty(&master,&slave,nullptr,nullptr,nullptr)==0) {
        close(master); close(slave); std::cout<<"[OK] PTY\n";
    } else { std::cerr<<"[!] PTY 不可用\n"; ok=false; }
    std::istringstream paths(env("PATH"));
    string s; bool ssh=false;
    while (std::getline(paths,s,':'))
        if (!s.empty() && access((s+"/ssh").c_str(),X_OK)==0) {
            ssh=true; std::cout<<"[OK] "<<s<<"/ssh\n"; break;
        }
    if (!ssh) std::cerr<<"[!] PATH 中找不到 ssh\n";
    return ok && ssh ? 0 : 1;
}
inline int cli(Args a) {
    Config cfg;
    if (a.size()>=2 && a[0]=="-F") {
        cfg.file=fs::absolute(a[1]).string();
        if (!fs::is_regular_file(cfg.file)) throw runtime_error("找不到 SSH 配置 "+cfg.file);
        a.erase(a.begin(),a.begin()+2);
    }
    auto cmd=a.empty()?string("enter"):a[0];
    if (cmd=="-h" || cmd=="--help" || cmd=="help") { std::cout<<help; return 0; }
    if (cmd=="--version") { std::cout<<"pxsh 0.1.1\n"; return 0; }
    if (cmd=="list") { std::cout<<inventory(cfg,false); return 0; }
    if (cmd=="doctor") return doctor();
    if (cmd=="sessions") {
        size_t live=0;
        for (auto& entry:fs::directory_iterator(runtimeRoot())) {
            auto id=entry.path().filename().string();
            if (id.size()!=7 || id.front()!='s') continue;
            try {
                auto state=State::load(entry.path().string());
                std::cout<<id<<"  "<<describe(state.current)<<"\n";
                ++live;
            } catch (...) {}
        }
        if (!live) std::cout<<"没有活动会话\n";
        return 0;
    }
    if (cmd=="switch") {
        if (a.size()!=3 || a[1].size()!=7 || a[1][0]!='s' ||
            a[1].find_first_not_of("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789")!=string::npos)
            throw runtime_error("用法 pxsh switch SESSION HOST");
        string dir=runtimeRoot()+"/"+a[1];
        State::load(dir);
        Target next=switchTarget(dir,a[2]);
        std::cout<<"[pxsh "<<a[1]<<"] "<<describe(next)<<"\n"; return 0;
    }
    if (cmd=="exec") {
        if (a.size()!=3) throw runtime_error("用法 pxsh exec HOST 'COMMAND'");
        Target t=cfg.hosts().get(a[1]);
        launch(cfg.ssh(t,remoteCommand(t,{"-c",a[2]},false),false,true));
    }
    string host;
    Args program;
    bool pathOnly=false;
    if (cmd=="run") {
        size_t i=1;
        if (a.size()>i && a[i]=="--path") { ++i; pathOnly=true; }
        if (i+2>=a.size() || a[i+1]!="--") throw runtime_error("用法 pxsh run [--path] HOST -- PROGRAM [ARGS...]");
        host=a[i];
        program=Args(a.begin()+i+2,a.end());
    } else {
        if (!a.empty() && cmd=="enter") a.erase(a.begin());
        if (a.size()>1) throw runtime_error("用法 pxsh enter [HOST]");
        host=a.empty()?choose(cfg):a.front();
    }
    auto t=cfg.hosts().get(host);
    signals();
    Session session(cfg,t);
    return session.execute(program,pathOnly);
}
} // namespace pxsh
int main(int argc,char** argv) {
    try {
        pxsh::Args args(argv+1,argv+argc);
        auto name=std::filesystem::path(argv[0]).filename().string();
        if (name=="bash" || name=="-bash" || (argc>1 &&
            (args[0]=="-c" || args[0]=="-lc" || args[0]=="-l" || args[0]=="-s"))) pxsh::forward(args);
        return pxsh::cli(args);
    } catch (const std::exception& e) {
        std::cerr<<"pxsh: "<<e.what()<<"\n";
        return 125;
    }
}
