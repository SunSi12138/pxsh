#pragma once
#include "platform.hpp"
#include <sys/file.h>

namespace pxsh {
// State is a single immutable snapshot for a command. No shell text, environment
// values or SSH credentials are persisted. A separate lock marks live sessions.
class Lock {
    int fd=-1;
public:
    Lock(const Lock&)=delete;
    Lock& operator=(const Lock&)=delete;
    Lock(const string& file,bool live=false) {
        fd=open(file.c_str(),O_RDWR|O_CREAT|O_NOFOLLOW|O_CLOEXEC,0600);
        if (fd<0) fault(file);
        if (flock(fd, LOCK_EX | (live ? LOCK_NB : 0))<0) {
            int e=errno; close(fd); errno=e; fault("锁定会话");
        }
    }
    ~Lock(){ if(fd>=0) close(fd); }
};
struct State {
    string file;
    Target current, previous;
    static State load(const string& dir) {
        struct stat st{};
        if (dir.empty() || dir[0]!='/' || lstat(dir.c_str(),&st) ||
            !S_ISDIR(st.st_mode) || st.st_uid!=geteuid() || (st.st_mode&077))
            throw runtime_error("会话不存在或目录权限不正确");
        int fd=open((dir+"/live").c_str(),O_RDONLY|O_NOFOLLOW|O_CLOEXEC);
        if (fd<0) throw runtime_error("会话已结束");
        bool alive=flock(fd,LOCK_SH|LOCK_NB)<0 && errno==EWOULDBLOCK;
        close(fd);
        if (!alive) throw runtime_error("会话已结束");
        std::ifstream in(dir+"/state");
        State s;
        for(auto p:{&s.file, &s.current.host, &s.current.shell, &s.current.cwd,
                     &s.previous.host, &s.previous.shell, &s.previous.cwd})
            if (!std::getline(in,*p)) throw runtime_error("会话记录不完整");
        if (s.current.host.empty()) throw runtime_error("会话没有目标");
        return s;
    }
    void save(const string& dir) const {
        string body;
        for(auto p:{&file,&current.host,&current.shell,&current.cwd,
                    &previous.host,&previous.shell,&previous.cwd}) {
            if (p->find_first_of("\r\n")!=string::npos) throw runtime_error("配置含换行符");
            body+=*p+"\n";
        }
        const auto tmp=dir+"/state.new";
        int fd=open(tmp.c_str(),O_WRONLY|O_CLOEXEC|O_CREAT|O_TRUNC|O_NOFOLLOW,0600);
        if (fd<0) fault(tmp);
        bool ok=sendAll(fd,body);
        if (close(fd)!=0 || !ok || rename(tmp.c_str(),(dir+"/state").c_str())) fault("更新会话");
    }
};
} // namespace pxsh
