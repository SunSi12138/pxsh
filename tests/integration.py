#!/usr/bin/env python3
"""离线黑盒测试。运行 python3 tests/integration.py [二进制路径]。"""
import errno
import os
import pty
import re
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

BINARY = Path(sys.argv.pop(1) if len(sys.argv) > 1 and not sys.argv[1].startswith("-")
              else Path(__file__).resolve().parents[1] / "pxsh").resolve()

# 只模拟 SSH 进程边界。远端使用独立环境、目录和系统 PATH，避免再次进入本机 shim。
SSH = r'''#!/usr/bin/python3
import os, sys
from pathlib import Path
host, *cmd = sys.argv[sys.argv.index("--") + 1:]
if host == "pxsh-default":
    host = "dev"
if host == "offline":
    print("offline: connection failed", file=sys.stderr)
    sys.exit(255)
if host not in ("dev", "gpu") or len(cmd) > 1:
    sys.exit(64)
home = Path(__file__).resolve().parents[1] / host
os.chdir(home)
env = dict(PATH=str(home.parent / "server") + ":/usr/bin:/bin", HOME=str(home), SHELL="/bin/bash", TEST_HOST=host,
           TERM="dumb", PS1=f"<{host}-ready> ", HISTFILE="/dev/null")
if cmd:
    os.execve(home.parent/"server/bash", ["bash", "-c", cmd[0]], env)
os.execve(home.parent/"server/bash", ["bash", "--noprofile", "--norc", "-i"], env)
'''

# 模拟一个常驻本地的 Agent。每轮都通过 PATH 新建 bash，输出自己的 PID 和实际执行环境。
AGENT = r'''#!/usr/bin/python3
import os, subprocess, sys
if "TEST_HOST" in os.environ:
    sys.exit("agent ran on the remote host")
pid = os.getpid()
def probe():
    output = subprocess.check_output(["bash", "-c", 'printf "%s" "${TEST_HOST:-local}"'],
                                     stdin=subprocess.DEVNULL, text=True)
    print(f"PROBE={pid}@{output}!", flush=True)
if len(sys.argv) > 1:
    print("ARG=" + sys.argv[1], flush=True)
    probe()
else:
    print(f"READY={pid}!", flush=True)
    for line in sys.stdin:
        if line.strip() == "quit":
            break
        if line.startswith("task "):
            os.environ["TASK_ID"] = line.split()[1]
        probe()
'''


class Terminal:
    """给 pxsh 一个有控制终端的独立会话，所有等待均有超时。"""
    def __init__(self, cwd, env, *args, argv0=None):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execve(BINARY, [argv0 or str(BINARY), *args], env)
        self.data = b""

    def send(self, text):
        os.write(self.fd, text.encode())

    def expect(self, pattern):
        deadline = time.monotonic() + 6
        while True:
            match = re.search(pattern.encode(), self.data)
            if match:
                self.data = self.data[match.end():]
                return match
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                break
            try:
                block = os.read(self.fd, 8192)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                break
            if not block:
                break
            self.data += block
        raise AssertionError(f"未匹配 {pattern!r}，收到 {self.data[-1200:]!r}")

    def control(self, cmd, result=None):
        self.send("\x1d")
        self.expect("pxsh> ")
        self.send(cmd + "\r")
        if result:
            self.expect(result)

    def check_shell(self, host):
        # 回显包含 %s 和变量名，只有真正执行结果才能满足正则。
        self.send("printf 'SHELL=%s!\\n' \"$TEST_HOST\"\r")
        self.expect(f"SHELL={host}!")

    def check_target(self, host, task=None, shell="bash"):
        prefix = "" if task is None else f"TASK_ID={task} "
        self.send(prefix + shell + " -c 'echo TARGET=${TEST_HOST:-local}!'\r")
        self.expect(f"TARGET={host}!")

    def finish(self):
        self.control("exit")
        self.wait_exit()

    def wait_exit(self):
        for _ in range(100):
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.pid = None
                if status:
                    raise AssertionError(f"pxsh 退出异常，wait status={status}")
                return
            time.sleep(0.03)
        raise AssertionError("pxsh 未能退出会话")

    def close(self):
        os.close(self.fd)
        if self.pid and not os.waitpid(self.pid, os.WNOHANG)[0]:
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)


class PxshTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="pxsh-")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        for sub in ("bin", "home/.ssh", "rt", "dev", "gpu", "local"):
            (root / sub).mkdir(mode=0o700, parents=True)
        # 本地模拟的远端使用单独的 Bash 路径，与客户端私有挂载隔离。
        (root / "server").mkdir()
        shutil.copyfile("/bin/bash", root / "server/bash")
        (root / "server/bash").chmod(0o700)
        self.root = root
        self.runtime = root / "rt/pxsh"
        for name, body in (("ssh", SSH), ("pxsh-probe", AGENT)):
            prog = root / "bin" / name
            prog.write_text(body, encoding="utf-8")
            prog.chmod(0o700)
        (root / "home/.ssh/config").write_text("Host dev\nHost gpu\nHost offline\n")
        self.cwd = root / "local"
        self.env = dict(PATH=f"{root}/bin:/usr/bin:/bin", HOME=str(root / "home"),
                        XDG_RUNTIME_DIR=str(root / "rt"), SHELL="/bin/bash", TERM="dumb",
                        HISTFILE="/dev/null")

    def cli(self, *args, stdin=b"", code=0):
        result = subprocess.run([BINARY, *args], cwd=self.cwd, env=self.env,
                                input=stdin, capture_output=True, timeout=8)
        self.assertEqual(result.returncode, code, result)
        return result

    def enter(self, host):
        term = Terminal(self.cwd, self.env, "enter", host)
        self.addCleanup(term.close)
        term.expect(f"<{host}-ready>")
        term.check_shell(host)
        return term

    def test_default_host_precedence(self):
        self.env["RENV_DEFAULT"] = "gpu"
        for host in ("gpu", "dev"):
            term = Terminal(self.cwd, self.env, "enter")
            self.addCleanup(term.close)
            term.expect(f"<{host}-ready>")
            term.check_shell(host)
            term.finish()
            self.env["PXSH_DEFAULT"] = "dev"

    def test_login_entry_points(self):
        for argv0, args in (("-pxsh", ()), (None, ("-l",)), (None, ("--login",)), (None, ())):
            with self.subTest(argv0=argv0, args=args):
                env = dict(self.env, PXSH_DEFAULT="dev")
                if not args and not argv0:
                    env["SHELL"] = str(BINARY)
                term = Terminal(self.cwd, env, *args, argv0=argv0)
                self.addCleanup(term.close)
                term.expect("<dev-ready>")
                term.check_shell("dev")
                term.finish()

    def test_no_default_starts_local_without_prompt(self):
        for argv0, args in (("-pxsh", ()), (None, ("--login",)), (None, ()),
                            (None, ("enter",)), (None, ("use", "--path"))):
            with self.subTest(argv0=argv0, args=args):
                term = Terminal(self.cwd, self.env, *args, argv0=argv0)
                self.addCleanup(term.close)
                term.expect(r"\[pxsh\] local\b")
                term.check_shell("")
                term.finish()

    def test_switch_picker_from_local(self):
        term = Terminal(self.cwd, self.env, argv0="-pxsh")
        self.addCleanup(term.close)
        term.expect(r"\[pxsh\] local\b")
        for selection, host in (("1", "dev"), ("0", "local"), ("gpu", "gpu"), ("local", "local")):
            term.control("switch", "选择目标.*> ")
            term.send(selection + "\r")
            term.expect(rf"\[pxsh\] {host}\b")
            term.check_shell("" if host == "local" else host)
        term.finish()

    def test_noninteractive_use_still_requires_target(self):
        self.cli("use", "--path", stdin=b"touch unexpected\n", code=125)
        self.assertFalse((self.cwd / "unexpected").exists())

    def test_login_default_alias(self):
        (self.root / "home/.ssh/config").write_text("Host gpu\nHost dev pxsh-default\n")
        term = Terminal(self.cwd, self.env, argv0="-pxsh")
        self.addCleanup(term.close)
        term.expect("<dev-ready>")
        term.check_shell("dev")
        term.finish()

    def test_incoming_ssh_login_stays_local(self):
        for key in ("SSH_CONNECTION", "SSH_TTY"):
            env = dict(self.env, SHELL=str(BINARY), PXSH_DEFAULT="dev", **{key: "test"})
            term = Terminal(self.cwd, env, argv0="-pxsh")
            self.addCleanup(term.close)
            term.check_shell("")
            term.send("exit 0\r")
            term.wait_exit()

    def test_noninteractive_shell_and_inactive_shim(self):
        script = 'printf "%s|%s|" "$0" "$1"; cat; exit 42'
        for incoming in (False, True):
            if incoming:
                self.env.update(SHELL=str(BINARY), SSH_CONNECTION="test", PXSH_DEFAULT="dev")
            result = self.cli("-c", script, "cli", "a b'$HOME", stdin=b"in\x00put", code=42)
            self.assertEqual(result.stdout, b"cli|a b'$HOME|in\x00put")
            self.assertEqual(result.stderr, b"")
        # 名为 bash 的转发入口缺失会话时始终拒绝执行。
        shim = self.root / "bin/bash"
        shim.symlink_to(BINARY)
        result = subprocess.run([shim, "-c", "touch unexpected"], cwd=self.cwd, env=self.env,
                                capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 125, result)
        self.assertFalse((self.cwd / "unexpected").exists())

    def test_login_failure_requires_explicit_action(self):
        env = dict(self.env, PXSH_DEFAULT="offline")
        term = Terminal(self.cwd, env, argv0="-pxsh")
        self.addCleanup(term.close)
        term.expect("retry.*退出> ")
        term.send("touch unexpected\r")
        term.expect("retry.*退出> ")
        self.assertFalse((self.cwd / "unexpected").exists())
        term.send("retry\r")
        term.expect("offline: connection failed")
        term.expect("retry.*退出> ")
        term.send("local\r")
        term.expect(r"\[pxsh\] local\b")
        term.check_shell("")
        term.control("switch gpu", r"\[pxsh\] gpu\b")
        term.check_shell("gpu")
        term.finish()

    def test_invalid_runtime_allows_explicit_local_login(self):
        (self.root / "rt/pxsh").write_text("not a directory")
        env = dict(self.env, PXSH_DEFAULT="dev")
        term = Terminal(self.cwd, env, "--login")
        self.addCleanup(term.close)
        term.expect("retry.*退出> ")
        term.send("local\r")
        term.expect("独立本地 Bash")
        term.check_shell("")
        term.send("exit 0\r")
        term.wait_exit()

    def test_no_session_and_stale_session_are_distinct(self):
        self.env.update(SHELL=str(BINARY), PXSH_DEFAULT="dev")
        result = self.cli(stdin=b"printf 'pipe-ok'; exit 33\n", code=33)
        self.assertEqual(result.stdout, b"pipe-ok")
        self.assertEqual(result.stderr, b"")
        self.env["PXSH_SESSION_DIR"] = str(self.root / "missing")
        self.cli("-c", "touch unexpected", code=125)
        self.assertFalse((self.cwd / "unexpected").exists())

    def test_reserved_local_never_redirects_existing_ssh_alias(self):
        self.cli("exec", "local", "touch unexpected", code=125)
        result = self.cli("run", "--path", "local", "--", "bash", "-c", "pwd")
        self.assertEqual(result.stdout.strip(), bytes(self.cwd))
        (self.root / "home/.ssh/config").write_text("Host dev\nHost local\n")
        self.cli("run", "--path", "local", "--", "touch", "unexpected", code=125)
        self.assertFalse((self.cwd / "unexpected").exists())
        term = self.enter("dev")
        term.control("switch local", "SSH 配置中已有 Host local")
        term.check_shell("dev")
        term.finish()

    def test_list_and_exec(self):
        hosts = self.cli("list").stdout.decode()
        for host in ("dev", "gpu", "offline"):
            self.assertRegex(hosts, rf"\b{host}\b")
        payload = b"input\x00$HOME\n"
        script = '''printf '%s:' "$TEST_HOST"; cat; echo diagnostic >&2; exit 37'''
        result = self.cli("exec", "dev", script, stdin=payload, code=37)
        self.assertEqual(result.stdout, b"dev:" + payload)
        self.assertIn(b"diagnostic", result.stderr)
        self.cli("exec", "offline", "touch unexpected", code=255)
        self.assertFalse((self.cwd / "unexpected").exists())

    def test_ssh_passthrough(self):
        # 只记录 OpenSSH 实际收到的参数，不用本地 Bash 解释 Windows 命令。
        ssh = self.root / "bin/ssh"
        ssh.write_text(r"""#!/usr/bin/python3
import os, sys
from pathlib import Path
Path(__file__).with_suffix(".args").write_bytes(b"\0".join(map(os.fsencode, sys.argv[1:])))
""")
        args = ssh.with_suffix(".args")
        script = r"""pwsh -Command "Get-Item 'D:\My Project' | Select-Object Name" """
        self.cli("exec", "gpu", script)
        argv = args.read_bytes().split(b"\0")
        self.assertEqual(argv[argv.index(b"--") + 1:], [b"gpu", script.encode()])
        self.assertIn(b"RemoteCommand=none", argv)

        (self.root / "home/.ssh/config").write_text(
            "Host dev\n    RemoteCommand zsh\n    # pxsh-shell bash\n    # pxsh-cwd /srv/app\n")
        term = Terminal(self.cwd, self.env, "enter", "dev")
        self.addCleanup(term.close)
        term.wait_exit()
        argv = args.read_bytes().split(b"\0")
        self.assertEqual(argv, [b"--", b"dev"])

    def test_run_and_exec_have_distinct_entry_points(self):
        # exec 在远端启动程序，run 保留本地程序，只转发它的 Bash 调用。
        remote = self.cli("exec", "dev", "pwd")
        local = self.cli("run", "--path", "dev", "--", "/bin/pwd")
        self.assertEqual(remote.stdout.strip(), bytes(self.root / "dev"))
        self.assertEqual(local.stdout.strip(), bytes(self.cwd))
        self.cli("run", "dev", "--", code=125)
        self.cli("exec", "local", "--", "true", code=125)

    def test_run_path(self):
        arg = """a b'"; $(echo wrong) $HOME"""
        result = self.cli("run", "--path", "dev", "--", "pxsh-probe", arg)
        self.assertIn(b"ARG=" + arg.encode(), result.stdout)
        self.assertRegex(result.stdout, rb"PROBE=\d+@dev!")

    def test_run_pipes(self):
        payload = b"stdin\x00$HOME"
        script = '''printf '%s:' "$TEST_HOST"; cat; printf 'diagnostic' >&2; exit 41'''
        result = self.cli("run", "--path", "gpu", "--", "bash", "-c", script,
                          stdin=payload, code=41)
        self.assertEqual(result.stdout, b"gpu:" + payload)
        self.assertIn(b"diagnostic", result.stderr)

    def test_run_failed_probe(self):
        self.cli("run", "--path", "offline", "--", "touch", "unexpected", code=125)
        self.assertFalse((self.cwd / "unexpected").exists())
        self.assertEqual(list((self.root / "rt/pxsh").glob("*")), [])

    def use(self, *flags):
        term = Terminal(self.cwd, self.env, "use", *flags, "dev")
        self.addCleanup(term.close)
        term.expect(r"\[pxsh\] dev\b")
        term.send("echo LOCAL=$PWD/$PXSH_SESSION!\r")
        term.expect("LOCAL=" + re.escape(str(self.cwd)) + "/!")
        return term

    def test_use_local_shell_and_live_agent(self):
        term = self.use("--path")
        for shell in ("bash", '"$SHELL"'):
            term.send(shell + " -c 'echo TARGET=\"$TEST_HOST\"!'\r")
            term.expect("TARGET=dev!")
        term.send("pxsh-probe; printf 'BACK=%s!\\n' \"$PWD\"\r")
        pid = term.expect(r"READY=(\d+)!").group(1).decode()
        term.send("probe\n")
        term.expect(f"PROBE={pid}@dev!")
        term.control("switch gpu", r"\[pxsh\] gpu\b")
        term.send("probe\n")
        term.expect(f"PROBE={pid}@gpu!")
        term.control("switch -", r"\[pxsh\] dev\b")
        term.send("probe\n")
        term.expect(f"PROBE={pid}@dev!")
        term.send("quit\n")
        term.expect("BACK=" + re.escape(str(self.cwd)) + "!")
        term.send("exit\r")
        term.wait_exit()
        self.assertEqual(list(self.runtime.iterdir()), [])

    def test_use_absolute_bash(self):
        self.strict_or_skip()
        term = self.use()
        term.send("/bin/bash -c 'echo ABS=\"$TEST_HOST\"!'\r")
        term.expect("ABS=dev!")
        term.send("exit\r")
        term.wait_exit()

    def test_scope_bindings_and_default(self):
        term = self.use("--path")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        for task in (None, ""):
            term.check_target("dev", task)
        # 同一个值并发首次使用时只分配一个编号。
        term.send("for i in 1 2 3 4; do TASK_ID=alpha bash -c 'echo TARGET=$TEST_HOST!' & done; wait\r")
        for _ in range(4):
            term.expect("TARGET=dev!")
        term.check_target("dev", "beta")
        term.control("status", r"@0\s+default\s+dev")
        term.expect(r"@1\s+alpha\s+dev")
        term.expect(r"@2\s+beta\s+dev")
        term.control("switch @1 gpu", r"@1\s+alpha\s+gpu")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.control("switch local", r"\[pxsh\] local\b")
        term.check_target("gpu", "alpha")
        term.check_target("dev", "beta")
        for task in (None, "", "gamma"):
            term.check_target("local", task)
        term.control("switch @1 -", r"@1\s+alpha\s+dev")
        term.check_target("dev", "alpha")
        term.control("switch @0 gpu")
        term.check_target("gpu")
        term.check_target("local", "gamma")
        term.control("scope off")
        term.check_target("gpu", "alpha")
        term.control("switch dev", r"\[pxsh\] dev\b")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.check_target("dev", "gamma")
        term.finish()

    def test_scope_picker_and_terminal_isolation(self):
        a = self.use("--path")
        b = self.use("--path")
        for term in (a, b):
            term.control("scope TASK_ID", r"Scope\s+TASK_ID")
            term.check_target("dev", "alpha")
        a.control("switch", "选择会话.*> ")
        a.send("1\r")
        a.expect("选择目标.*> ")
        a.send("2\r")
        a.expect(r"@1\s+alpha\s+gpu")
        self.cli("switch", "local", code=125)
        self.cli("switch", "@1", "local", code=125)
        self.cli("switch", "--id", "alpha", "local", code=125)
        a.control("switch @99 local", "pxsh:")
        a.control("scope BAD-NAME", "pxsh:")
        a.control("switch @1 offline", "switch failed:.*offline")
        a.control("scope", r"Scope\s+TASK_ID")
        a.check_target("gpu", "alpha")
        a.check_target("dev")
        b.check_target("dev", "alpha")
        a.finish()
        b.finish()

    def test_scope_absolute_bash(self):
        self.strict_or_skip()
        term = self.use()
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.check_target("dev", "alpha", "/bin/bash")
        term.control("switch @1 gpu", r"@1\s+alpha\s+gpu")
        term.check_target("gpu", "alpha", "/bin/bash")
        term.check_target("dev", "beta", "/bin/bash")
        term.finish()

    def test_scope_at_service_start(self):
        cfg = self.root / "home/.ssh/config"
        term = Terminal(self.cwd, self.env, "--scope", "TASK_ID", "-F", str(cfg),
                        "run", "--path", "dev", "--", "pxsh-probe")
        self.addCleanup(term.close)
        pid = term.expect(r"READY=(\d+)!").group(1).decode()

        def task(name, host):
            term.send(f"task {name}\r")
            term.expect(f"PROBE={pid}@{host}!")

        task("alpha", "dev")
        task("beta", "dev")
        term.control("scopes", r"@2\s+beta\s+dev")
        term.control("switch @1", "选择目标.*> ")
        term.send("gpu\r")
        term.expect(r"@1\s+alpha\s+gpu")
        task("alpha", "gpu")
        task("beta", "dev")
        term.control("scope OTHER_ID", r"Scope\s+OTHER_ID")
        term.control("switch @1 local", "pxsh:")
        task("alpha", "dev")
        term.send("quit\r")
        term.wait_exit()
        self.assertEqual(list((self.root / "rt/pxsh").iterdir()), [])

    def start_service(self, host, *program, follow=False):
        before = set(self.runtime.glob("*"))
        flags = ["--follow"] if follow else []
        proc = subprocess.Popen(
            [BINARY, "--scope", "TASK_ID", "run", *flags, "--path", host, "--", *program],
            cwd=self.cwd, env=self.env, start_new_session=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(proc.communicate, timeout=6)
        self.addCleanup(proc.kill)

        def reply():
            self.assertTrue(select.select([proc.stdout], [], [], 6)[0], "Agent 响应超时")
            return os.read(proc.stdout.fileno(), 1024)

        ready = reply()
        match = re.fullmatch(rb"READY=(\d+)!\n", ready)
        self.assertIsNotNone(match, ready)
        pid = match.group(1).decode()
        if follow:
            # 等启动器退出并由 pxsh 接管子进程，避免误测启动器仍在运行的情况。
            for _ in range(300):
                if f"PPid:\t{proc.pid}\n" in Path(f"/proc/{pid}/status").read_text():
                    break
                time.sleep(.01)
            else:
                self.fail("pxsh 未接管后台进程")

        def task(name, host):
            proc.stdin.write(f"task {name}\n".encode())
            proc.stdin.flush()
            self.assertEqual(reply(), f"PROBE={pid}@{host}!\n".encode())

        directory, = set(self.runtime.glob("*")) - before
        return proc, directory, task

    def stop_service(self, proc, directory):
        out, err = proc.communicate(b"quit\n", timeout=6)
        self.assertEqual(proc.returncode, 0, err)
        self.assertEqual(out, b"")
        self.assertFalse(directory.exists())

    def test_scope_headless_service(self):
        proc, directory, task = self.start_service("dev", "pxsh-probe")
        task("alpha", "dev")
        status = self.cli("status").stdout
        self.assertTrue(status.startswith(b"Scope  TASK_ID\n"))
        for args in [("sessions",), ("status", "sAb1234"), ("switch", "sAb1234", "gpu"),
                     ("switch", "sAb1234", "@1", "gpu"), ("switch", "sAb1234", "--id", "alpha", "gpu")]:
            self.cli(*args, code=125)
        for row in (rb"Scope\s+TASK_ID", rb"@0\s+default\s+dev", rb"@1\s+alpha\s+dev"):
            self.assertRegex(status, row)
        self.cli("switch", "@1", "gpu")
        self.cli("switch", "@0", "local")
        task("alpha", "gpu")
        task("beta", "local")

        before = self.cli("status").stdout
        for args in [("dev",), ("@99", "dev"), ("@1", "offline"), ("--id", "new", "offline")]:
            self.cli("switch", *args, code=125)
            self.assertEqual(self.cli("status").stdout, before)
        self.cli("switch", "@1", "-")
        task("alpha", "dev")
        self.cli("switch", "--id", "future", "gpu")
        self.assertRegex(self.cli("status").stdout, rb"@3\s+future\s+gpu")
        task("future", "gpu")
        task("beta", "local")
        self.stop_service(proc, directory)

    def test_auto_service_and_current_terminal(self):
        term = self.use("--path")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        self.cli("status", code=125)
        self.cli("switch", "@0", "gpu", code=125)
        proc, directory, task = self.start_service("local", "pxsh-probe")
        task("alpha", "local")
        status = self.cli("status").stdout
        self.assertRegex(status, rb"@1\s+alpha\s+local")
        self.assertNotIn(directory.name.encode(), status)
        self.cli("switch", "@0", "gpu")
        task("other", "gpu")

        # 同名标识、同一编号，当前终端仍优先于唯一的后台服务。
        binary = shlex.quote(str(BINARY))
        term.send(f"TASK_ID=alpha {binary} switch gpu; echo RESULT=$?!\r")
        term.expect("RESULT=0!")
        term.check_target("gpu", "alpha")
        term.check_target("dev")
        term.send(f"{binary} status\r")
        term.expect(r"@1\s+alpha\s+gpu")
        term.send(f"{binary} switch @1 dev; echo RESULT=$?!\r")
        term.expect("RESULT=0!")
        term.check_target("dev", "alpha")
        task("alpha", "local")
        term.finish()
        self.stop_service(proc, directory)

    def test_ambiguous_services_do_not_switch(self):
        a, first, task_a = self.start_service("dev", "pxsh-probe")
        b, second, task_b = self.start_service("dev", "pxsh-probe")
        task_a("alpha", "dev")
        task_b("alpha", "dev")
        for args in [("status",), ("switch", "@1", "gpu"), ("switch", "--id", "alpha", "gpu")]:
            error = self.cli(*args, code=125).stderr
            for directory in (first, second):
                self.assertNotIn(directory.name.encode(), error)
        task_a("alpha", "dev")
        task_b("alpha", "dev")
        self.stop_service(b, second)
        self.cli("switch", "@1", "local")
        task_a("alpha", "local")
        self.stop_service(a, first)

    def test_stale_session_never_selects_another_service(self):
        proc, directory, task = self.start_service("dev", "pxsh-probe")
        task("alpha", "dev")
        term = self.use("--path")
        expired, = set(self.runtime.iterdir()) - {directory}
        term.finish()
        self.env["PXSH_SESSION_DIR"] = str(expired)
        self.cli("status", code=125)
        self.cli("switch", "@1", "gpu", code=125)
        task("alpha", "dev")
        self.stop_service(proc, directory)

    def test_auto_service_uses_scope_value_without_registering_on_status(self):
        proc, directory, task = self.start_service("local", "pxsh-probe")
        # 崩溃留下的状态文件没有活动锁，不应作为第二个服务。
        stale = self.runtime / "stale"
        stale.mkdir(mode=0o700)
        (stale / "live").touch()
        shutil.copyfile(directory / "state", stale / "state")
        self.env["TASK_ID"] = "alpha"
        self.assertNotIn(b"alpha", self.cli("status").stdout)
        self.assertEqual(self.cli("switch", "gpu").stdout, b"@1  alpha  gpu\n")
        task("alpha", "gpu")
        task("beta", "local")
        self.cli("switch", "-")
        task("alpha", "local")
        self.stop_service(proc, directory)
        self.cli("status", code=125)

    def test_follow_detached_service(self):
        launch = "import subprocess; subprocess.Popen(['pxsh-probe'], start_new_session=True)"
        proc, directory, task = self.start_service("local", sys.executable, "-c", launch, follow=True)
        task("alpha", "local")
        self.cli("switch", "--id", "alpha", "gpu")
        self.assertRegex(self.cli("status").stdout, rb"@1\s+alpha\s+gpu")
        task("alpha", "gpu")
        task("beta", "local")
        self.stop_service(proc, directory)

    def test_follow_launcher_exit(self):
        for flags in (("--path",), ()):
            with self.subTest(flags=flags):
                if not flags:
                    self.strict_or_skip()
                run = ("run", "--follow", *flags, "local", "--")
                self.cli(*run, "/bin/true", code=125)
                self.cli(*run, "/bin/sh", "-c", "exit 42", code=42)
                self.assertEqual(list((self.root / "rt/pxsh").iterdir()), [])

    def test_scope_invalid_arguments(self):
        for args in [("--scope",), ("--scope", "9ID", "use", "--path", "dev"),
                     ("--scope", "KEY", "exec", "dev", "echo unexpected")]:
            self.cli(*args, code=125)
        term = self.use("--path")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.send("TASK_ID='bad value' bash -c 'echo TARGET=$TEST_HOST!' || echo RESULT=$?!\r")
        term.expect("RESULT=125!")
        term.check_target("dev", "first")
        term.control("status", r"@1\s+first\s+dev")
        term.finish()

    def test_independent_terminals(self):
        a = self.enter("dev")
        b = self.enter("gpu")
        # 未按热键时，控制命令示例必须原样交给远端。
        a.send("printf 'LITERAL=%s!\\n' 'switch gpu'\r")
        a.expect("LITERAL=switch gpu!")
        a.check_shell("dev")
        a.control("switch gpu", r"\[pxsh\] gpu\b")
        a.check_shell("gpu")
        a.control("switch -", r"\[pxsh\] dev\b")
        a.check_shell("dev")
        b.check_shell("gpu")
        a.finish()
        b.check_shell("gpu")
        b.finish()

    def strict_or_skip(self):
        check = subprocess.run([BINARY, "doctor"], cwd=self.cwd, env=self.env,
                               capture_output=True, timeout=5)
        if check.returncode:
            self.skipTest("系统不支持当前用户建立命名空间 " + check.stderr.decode())
    
    def test_absolute_path(self):
        self.strict_or_skip()
        original = os.stat("/bin/bash")
        for bash in ("/bin/bash", "/usr/bin/bash", "bash"):
            if bash.startswith("/") and not Path(bash).exists():
                continue
            r = self.cli("run", "dev", "--", bash, "-c",
                         'echo "$TEST_HOST|$1"; cat; exit 39', "a", "O'Neil $HOME",
                         stdin=b"stream", code=39)
            self.assertEqual(r.stdout, b"dev|O'Neil $HOME\nstream")
        self.assertEqual(os.stat("/bin/bash").st_ino, original.st_ino)
        self.assertFalse((self.root/"rt/pxsh").stat().st_mode & 0o077)
        self.assertEqual(list((self.root/"rt/pxsh").iterdir()), [])

    def test_strict_live_agent_switch(self):
        self.strict_or_skip()
        agent = self.root / "bin/pxsh-probe"
        agent.write_text(AGENT.replace('["bash",', '["/bin/bash",'))
        term = self.enter("dev")
        term.control("local pxsh-probe")
        pid = term.expect(r"READY=(\d+)!").group(1).decode()
        term.send("probe\n")
        term.expect(f"PROBE={pid}@dev!")
        self.cli("switch", "gpu", code=125)
        term.control("switch gpu", r"\[pxsh\] gpu\b")
        term.send("probe\n")
        term.expect(f"PROBE={pid}@gpu!")
        term.control("switch local", r"\[pxsh\] local\b")
        term.send("probe\n")
        term.expect(f"PROBE={pid}@local!")
        term.control("switch -", r"\[pxsh\] gpu\b")
        term.send("probe\n")
        term.expect(f"PROBE={pid}@gpu!")
        term.control("switch dev", r"\[pxsh\] dev\b")
        term.send("probe\n")
        term.expect(f"PROBE={pid}@dev!")
        term.finish()
        self.cli("switch", "gpu", code=125)

    def test_picker_and_shell_state(self):
        term = self.enter("dev")
        term.send("export FOO=pxsh_test_1\r")
        term.expect("<dev-ready>")
        term.control("switch", "选择目标.*> ")
        term.send("2\r")
        term.expect(r"\[pxsh\] gpu\b")
        term.check_shell("gpu")
        term.control("switch -", r"\[pxsh\] dev\b")
        term.send("printf 'bar-%s!\\n' \"$FOO\"\r")
        term.expect("bar-pxsh_test_1!")
        term.finish()

    def test_switch_local_preserves_both_shells(self):
        term = self.enter("dev")
        term.send("export SAVED=remote\r")
        term.expect("<dev-ready>")
        term.control("switch local", r"\[pxsh\] local\b")
        term.send("export SAVED=local; bash -c 'echo HERE=$SAVED/$TEST_HOST/$PXSH_SESSION_DIR!'\r")
        term.expect("HERE=local//!")
        for host, value in (("dev", "remote"), ("local", "local")):
            term.control("switch -", rf"\[pxsh\] {host}\b")
            term.send("printf 'KEPT=%s!\\n' \"$SAVED\"\r")
            term.expect(f"KEPT={value}!")
        term.finish()

    def test_custom_file_and_ignored_hints(self):
        config = self.root / "other config"
        config.write_text("Host dev\n   # pxsh-shell zsh\n   # pxsh-cwd /missing/path\n")
        result = self.cli("-F", str(config), "exec", "dev", "pwd")
        self.assertEqual(result.stdout.strip(), bytes(self.root / "dev"))
        result = self.cli("-F", str(config), "run", "--path", "dev", "--", "bash", "-c", "pwd")
        self.assertEqual(result.stdout.strip(), bytes(self.root / "dev"))
        self.cli("exec", "dev", "", code=125)
        self.cli("exec", "-o", "test", code=125)

    def test_local_bash_launcher(self):
        self.strict_or_skip()
        app = self.root / "bin/wrapped-app"
        app.write_text("""#!/usr/bin/env bash
printf 'launcher=%s\\n' "$PWD"
exec /usr/bin/bash -c 'printf "remote=%s" "$TEST_HOST"'
""")
        app.chmod(0o700)
        result=self.cli("run", "gpu", "--", "wrapped-app")
        self.assertEqual(result.stdout, f"launcher={self.cwd}\nremote=gpu".encode())

    def local_pane(self):
        term = Terminal(self.cwd, self.env, "enter", "local")
        self.addCleanup(term.close)
        term.expect(r"\[pxsh\] local\b")
        return term

    def test_current_switch_with_keyboard(self):
        term = self.local_pane()
        self.cli("switch", "gpu", code=125)
        term.send("echo CONTROL=$PXSH_CONTROL_DIR!\r")
        self.env["PXSH_CONTROL_DIR"] = term.expect(r"CONTROL=(/[^!\r\n]+)!").group(1).decode()
        self.cli("switch", "gpu")
        term.check_shell("gpu")
        self.cli("switch", "offline", code=125)
        term.check_shell("gpu")
        term.finish()

    def test_current_switch_idle_and_final_output(self):
        term = self.local_pane()
        term.send(f"{shlex.quote(str(BINARY))} switch gpu\r")
        # 不按键也应收到切换提示，远端退出前未换行的最后一段输出必须可见。
        term.expect(r"\[pxsh\] gpu\b")
        term.send("printf 'FINAL=%s!' \"$TEST_HOST\"; exit\r")
        term.expect("FINAL=gpu!")
        term.wait_exit()

    def test_background_output(self):
        term=self.enter("dev")
        term.send("(sleep .25; yes x | head -n 100000; echo DONE > marker) &\r")
        term.expect("<dev-ready>")
        term.control("switch gpu", r"\[pxsh\] gpu\b")
        term.check_shell("gpu")
        for _ in range(160):
            if (self.root/"dev/marker").exists():
                break
            time.sleep(.025)
        self.assertTrue((self.root/"dev/marker").exists())
        term.finish()

    def test_live_agent_switch(self):
        term = self.enter("dev")
        term.control("local --path pxsh-probe")
        pid = term.expect(r"READY=(\d+)!").group(1).decode()

        def probe(host):
            term.send("probe\n")
            term.expect(f"PROBE={pid}@{host}!")

        probe("dev")
        term.control("switch local", r"\[pxsh\] local\b")
        probe("local")
        term.control("switch -", r"\[pxsh\] dev\b")
        probe("dev")
        term.control("switch gpu", r"\[pxsh\] gpu\b")
        probe("gpu")
        term.control("switch offline", r"switch failed:.*offline")
        term.control("status", r"\[pxsh\] gpu\b")
        probe("gpu")
        term.control("switch -", r"\[pxsh\] dev\b")
        probe("dev")
        term.send("quit\n")
        term.expect("<dev-ready>")
        term.check_shell("dev")
        term.finish()


if __name__ == "__main__":
    unittest.main(verbosity=2)
