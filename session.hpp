#pragma once
#include "hosts.hpp"
#include "platform.hpp"
#include "remote.hpp"
#include "state.hpp"
#include <map>
#include <memory>
#include <chrono>

namespace pxsh {
struct Config {
    string file;
    Hosts hosts() const { return Hosts(file.empty() ? env("HOME")+"/.ssh/config" : file); }
    Args ssh(const Target& t, const string& command, bool tty, bool batch) const {
        Args a{"ssh"};
        if (!file.empty()) a.insert(a.end(),{"-F",file});
        if (batch) a.insert(a.end(),{"-o","BatchMode=yes","-o","ConnectTimeout=10"});
        if (!command.empty()) a.insert(a.end(),{"-o","RemoteCommand=none"});
        a.insert(a.end(),{tty?"-tt":"-T","--",t.host});
        if (!command.empty()) a.push_back(command);
        return a;
    }
    bool probe(const Target& t) const {
        auto a=ssh(t,probeCommand(t),false,true);
        pid_t child=fork();
        if (child<0) fault("fork");
        if (!child) {
            signals(true);
            int fd=open("/dev/null",O_RDWR);
            if (fd<0 || dup2(fd,0)<0 || dup2(fd,1)<0) _exit(126);
            close(fd);
            try { launch(a); } catch (...) { _exit(127); }
        }
        auto deadline=std::chrono::steady_clock::now()+std::chrono::seconds(14);
        int status;
        while (std::chrono::steady_clock::now()<deadline && !stopFlag) {
            auto result=waitpid(child,&status,WNOHANG);
            if (result==child) return exitCode(status)==0;
            if (result<0 && errno!=EINTR) return false;
            usleep(20000);
        }
        hangup(child,-1);
        return false;
    }
};
inline Target switchTarget(const string& dir,const string& dest) {
    Lock writer(dir+"/update");
    State state=State::load(dir);
    Config cfg{state.file};
    if (dest=="-" && state.previous.host.empty()) throw runtime_error("没有上一个目标");
    Target next=dest=="-" ? state.previous : cfg.hosts().get(dest);
    if (next.host==state.current.host) return state.current;
    if (!cfg.probe(next))
        throw runtime_error("switch failed: "+next.host+"，仍使用 "+state.current.host);
    state.previous=state.current;
    state.current=next;
    state.save(dir);
    return next;
}
inline string describe(const Target& t) {
    return t.host+"  ["+t.shell+"]  "+(t.cwd.empty()?"~":t.cwd);
}
inline string inventory(const Config& cfg,bool numbers) {
    std::ostringstream text;
    int i=0;
    for (const Target& t:cfg.hosts().list()) {
        if (numbers) text<<++i<<") ";
        text<<describe(t)<<"\n";
    }
    if (text.str().empty()) return "未找到具体 Host 别名，仍可直接指定 SSH 目标。\n";
    return text.str();
}
inline Args split(const string& s) {
    string word;
    Args a;
    bool have=false;
    char quote=0;
    for (size_t i=0;i<s.size();++i) {
        char c=s[i];
        if (c=='\\' && quote!='\'') {
            if (++i==s.size()) throw runtime_error("转义不完整");
            word+=s[i]; have=true;
        } else if (quote) {
            if (c==quote) quote=0; else word+=c;
        } else if (c=='\'' || c=='"') { quote=c; have=true; }
        else if (c==' ' || c=='\t') {
            if (have) { a.push_back(word); word.clear(); have=false; }
        } else { word+=c; have=true; }
    }
    if (quote) throw runtime_error("引号未闭合");
    if (have) a.push_back(word);
    return a;
}

struct Child {
    pid_t pid=-1;
    int fd=-1;
    string last, pending;
    bool truncated=false;
    ~Child(){ hangup(pid,fd); }
    Child(const Child&)=delete;
    Child(Terminal& term,const Args& a,const Runtime* run=nullptr,bool pathOnly=false) {
        pid_t parent=getpid();
        if (term.enabled) pid=forkpty(&fd,nullptr,&term.original,&term.size);
        else pid=fork();
        if (pid<0) fault("启动终端");
        if (!pid) {
            signals(true);
            prctl(PR_SET_PDEATHSIG,SIGHUP);
            if (getppid()!=parent) _exit(125);
            try {
                if (run) launch(configureAgent(*run,pathOnly,a));
                launch(a);
            } catch (const std::exception& e) {
                std::cerr<<"pxsh: "<<e.what()<<"\n";
                _exit(126);
            }
        }
        if (fd>=0) fcntl(fd,F_SETFD,FD_CLOEXEC);
    }
    void output(bool visible=true) {
        char buf[16384];
        auto n=read(fd,buf,sizeof(buf));
        if (n<=0) return;
        string data(buf,n);
        if (visible) {
            if (!sendAll(1,data)) stopFlag=SIGHUP;
        } else {
            pending+=data;
            constexpr size_t limit=128*1024;
            if (pending.size()>limit) {
                pending.erase(0,pending.size()-limit);
                truncated=true;
            }
        }
        auto pos=data.rfind('\n');
        if (pos!=string::npos) last=data.substr(pos+1);
        else last+=data;
        if (last.size()>512) last.clear();
    }
    void drain() {
        pollfd f{fd,POLLIN,0};
        for (int i=0; i<64 && fd>=0 && poll(&f,1,0)>0 && (f.revents&POLLIN); ++i) output();
    }
};

class Session {
    Config cfg;
    Runtime run;
    Terminal tty;
    Target current;
    Lock lifetime{run.dir+"/live",true};
    std::map<string,std::unique_ptr<Child>> shells;
    std::unique_ptr<Child> agent;
    bool standalone=false, done=false, editing=false, picking=false;
    int result=0;
    string input;
    std::vector<Target> choices;
    Child* active() {
        if (agent) return agent.get();
        auto it=shells.find(current.host);
        return it==shells.end()?nullptr:it->second.get();
    }
    string status() const {
        return "[pxsh "+run.id+"] "+describe(current)+(agent?"  · 本地程序":"  · SSH");
    }
    void say(const string& text) const {
        string out;
        for (char c:text) {
            if (c=='\n' && tty.enabled) out+='\r';
            out+=c;
        }
        if (out.empty() || out.back()!='\n') out+=tty.enabled?"\r\n":"\n";
        sendAll(2,out);
    }
    void redraw() {
        auto child=active();
        if (child && child->fd>=0) {
            if (!child->pending.empty()) {
                if (child->truncated) say("[pxsh] 后台输出已截断，仅显示最后 128 KiB");
                sendAll(1,child->pending);
                child->pending.clear();
                child->truncated=false;
            } else if (!agent && child->last.find('\033')==string::npos) sendAll(1,child->last);
            kill(child->pid,SIGWINCH);
        }
    }
    void ensureShell(const Target& t) {
        if (shells.count(t.host)) return;
        auto a=cfg.ssh(t,remoteCommand(t,{},true),true,false);
        shells.emplace(t.host,std::make_unique<Child>(tty,a));
    }
    void startLocal(Args a,bool pathOnly) {
        if (agent) throw runtime_error("当前已有本地程序，先退出该程序");
        if (!a.empty() && a.front()=="--path") { pathOnly=true; a.erase(a.begin()); }
        if (!a.empty() && a.front()=="--") a.erase(a.begin());
        if (a.empty()) throw runtime_error("用法 local [--path] PROGRAM [args...]");
        if (!cfg.probe(current)) throw runtime_error("目标拒绝非交互 SSH 或 Shell/目录不可用: "+current.host);
        if (pathOnly) say("pxsh: PATH 模式，仅通过 PATH 或 $SHELL 调用的 Bash 会转发。");
        agent=std::make_unique<Child>(tty,a,&run,pathOnly);
    }
    void syncTarget(bool fromKeyboard=false) {
        auto state=State::load(run.dir);
        if (state.current.host==current.host) return;
        if (!agent) ensureShell(state.current);
        current=state.current;
        if (!fromKeyboard && tty.enabled) { say("\n"+status()); redraw(); }
    }
    void change(const string& dest) {
        switchTarget(run.dir,dest);
        syncTarget(true);
    }
    void reap() {
        int st;
        pid_t pid;
        while ((pid=waitpid(-1,&st,WNOHANG))>0) {
            if (agent && agent->pid==pid) {
                agent->pid=-1;
                agent->drain();
                agent.reset();
                if (standalone) { done=true; result=exitCode(st); }
                else {
                    ensureShell(current);
                    say("\n"+status());
                    redraw();
                }
                continue;
            }
            for (auto it=shells.begin();it!=shells.end();++it) {
                if (it->second->pid!=pid) continue;
                it->second->pid=-1;
                if (it->second.get()==active()) {
                    it->second->drain();
                    result=exitCode(st);
                    done=true;
                }
                shells.erase(it);
                break;
            }
        }
    }
    void prompt() { sendAll(2, picking?"选择目标 (序号或名称)> ":"pxsh> "); }
    void control() {
        string line=input;
        input.clear(); editing=false;
        bool choose=picking;
        picking=false;
        try {
            Args a=split(line);
            if (choose && !a.empty()) {
                if (a.size()!=1) throw runtime_error("只接受一个目标");
                if (a[0].find_first_not_of("0123456789")==string::npos) {
                    size_t n=std::stoul(a[0]);
                    if (!n || n>choices.size()) throw runtime_error("序号不在列表中");
                    a[0]=choices.at(n-1).host;
                }
                a.insert(a.begin(),"switch");
            }
            if (a.empty() || a[0]=="back") {}
            else if (a[0]=="exit" || a[0]=="quit") { done=true; return; }
            else if (a[0]=="status") say(status());
            else if (a[0]=="list") say(inventory(cfg,true));
            else if (a[0]=="switch" || a[0]=="enter") {
                if (a.size()==1) {
                    choices=cfg.hosts().list();
                    say(inventory(cfg,true));
                    picking=editing=true; prompt(); return;
                }
                if (a.size()!=2) throw runtime_error("用法 switch [HOST|-]");
                change(a[1]);
                say(status());
            } else if (a[0]=="local" || a[0]=="run") {
                startLocal(Args(a.begin()+1,a.end()),false);
                return;
            } else if (a[0]=="send" && a.size()==2 && a[1]=="ctrl-]") {
                if (auto child=active()) sendAll(child->fd,"\035");
            } else say("switch [HOST|-] · list · status · local [--path] PROGRAM · back · exit · send ctrl-]");
        } catch(const std::exception& e) { say(string("pxsh: ")+e.what()); }
        redraw();
    }
    void keyboard() {
        char buf[4096];
        auto n=read(0,buf,sizeof(buf));
        if (n<0 && errno==EINTR) return;
        if (n<=0) { done=true; return; }
        const string chunk(buf,n);
        for (size_t i=0;i<chunk.size() && !done;) {
            if (!editing) {
                auto pos=chunk.find('\035',i);
                if (auto c=active(); c && pos!=i) sendAll(c->fd,chunk.substr(i,pos-i));
                if (pos==string::npos) return;
                i=pos+1;
                editing=true; picking=false; input.clear();
                say("\n"+status()+"\n[ switch · list · status · local PROGRAM · exit · 回车返回 ]");
                prompt();
                continue;
            }
            unsigned char c=chunk[i++];
            if (c=='\r' || c=='\n') {
                if (c=='\r' && i<chunk.size() && chunk[i]=='\n') ++i;
                say(""); control();
            } else if (c==3 || c==27 || c==29 || c==4) {
                input.clear(); picking=editing=false; say(""); redraw();
            } else if (c==127 || c==8) {
                if (!input.empty()) {
                    size_t j=input.size()-1;
                    while (j && (static_cast<unsigned char>(input[j]) & 0xc0)==0x80) --j;
                    input.resize(j); sendAll(2,"\r\033[K"); prompt(); sendAll(2,input);
                }
            } else if (c==21) { input.clear(); sendAll(2,"\r\033[K"); prompt(); }
            else if (c>=32 && input.size()<4096) { input+=char(c); sendAll(2,string(1,char(c))); }
        }
    }
public:
    Session(Config config,Target t):cfg(std::move(config)),current(std::move(t)) {
        run.prepare();
        State{cfg.file,current,{}}.save(run.dir);
    }
    int execute(const Args& command,bool pathOnly) {
        standalone=!command.empty();
        if (isatty(0) && isatty(1) && isatty(2)) tty.begin();
        else if (!standalone) throw runtime_error("enter 需要真实终端，非交互执行请用 pxsh exec");
        if (standalone) startLocal(command,pathOnly);
        else ensureShell(current);
        if (tty.enabled) say(status()+"  ·  Ctrl+] 打开控制栏");
        while (!done && !stopFlag) {
            reap();
            if (done) break;
            if (resized) {
                resized=0; tty.resize();
                for (auto& s:shells) ioctl(s.second->fd,TIOCSWINSZ,&tty.size);
                if (agent && agent->fd>=0) ioctl(agent->fd,TIOCSWINSZ,&tty.size);
            }
            syncTarget();
            // Keep inactive PTYs draining, even while the local control bar owns input.
            std::vector<Child*> children;
            std::vector<pollfd> fds{{tty.enabled?0:-1,POLLIN,0}};
            for (auto& s:shells) children.push_back(s.second.get());
            if (agent) children.push_back(agent.get());
            for (auto* c:children) fds.push_back({c->fd,POLLIN,0});
            int count=poll(fds.data(),fds.size(),100);
            if (count<0) { if (errno==EINTR) continue; fault("poll"); }
            if (fds[0].revents) syncTarget();
            for (size_t i=0; i<children.size(); i++) {
                auto* child=children[i];
                if (fds[i+1].revents & POLLIN) child->output(!editing && child==active());
            }
            if (fds[0].revents) keyboard();
        }
        return stopFlag ? 128+stopFlag : result;
    }
};
} // namespace pxsh
