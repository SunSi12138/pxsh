#!/usr/bin/env python3
"""Offline black-box tests. Run python3 tests/integration.py [binary]."""
import errno
import fcntl
import os
import pty
import re
import select
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unittest
from pathlib import Path

BINARY = Path(sys.argv.pop(1) if len(sys.argv) > 1 and not sys.argv[1].startswith("-")
              else Path(__file__).resolve().parents[1] / "pxsh").resolve()

# Mock only the SSH boundary. A separate PATH keeps the server out of the client shim.
SSH = r'''#!/usr/bin/python3
import os, sys
from pathlib import Path
sep = sys.argv.index("--")
if "-G" in sys.argv[1:sep]:
    sys.exit(0)
if "TEST_SSH_FLAGS" in os.environ:
    with open(os.environ["TEST_SSH_FLAGS"], "a") as log:
        print(*(a for a in sys.argv[1:sep] if a in ("-tt", "-t", "-T")), file=log)
host, *cmd = sys.argv[sep + 1:]
if host == "pxsh-default":
    host = "dev"
if host == "offline":
    print("offline: connection failed", file=sys.stderr)
    sys.exit(255)
if host not in ("dev", "gpu") or len(cmd) > 1:
    sys.exit(64)
home = Path(__file__).resolve().parents[1] / host
os.chdir(home)
shell = Path(os.environ.get("TEST_SHELL", home.parent / "server/bash"))
env = dict(PATH=str(home.parent / "server") + ":/usr/bin:/bin", HOME=str(home), SHELL=str(shell), TEST_HOST=host,
           TERM="dumb", PS1=f"<{host}-ready> ", HISTFILE="/dev/null")
if cmd:
    os.execve(shell, [shell.name, "-c", cmd[0]], env)
if "-T" in sys.argv[1:sep]:
    os.execve(shell, [shell.name], env)
os.execve(home.parent/"server/bash", ["bash", "--noprofile", "--norc", "-i"], env)
'''

# A long-lived local agent resolves bash on each probe and reports its PID and target.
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
    """Run pxsh with a controlling terminal and bounded waits."""
    def __init__(self, cwd, env, *args, argv0=None, redirect=None):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            if redirect is not None:
                with open(os.devnull, "r+b") as null:
                    os.dup2(null.fileno(), redirect)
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
        raise AssertionError(f"expected {pattern!r}, got {self.data[-1200:]!r}")

    def control(self, cmd, result=None):
        self.send("pxsh " + cmd + "\r")
        if result:
            self.expect(result)

    def start_local(self, cmd):
        self.control("local " + cmd, "Start locally.*y/N")
        self.send("y\r")

    def check_shell(self, host):
        # The echoed input contains %s and cannot match the expected output.
        self.send("printf 'SHELL=%s!\\n' \"$TEST_HOST\"\r")
        self.expect(f"SHELL={host}!")

    def check_target(self, host, task=None, shell="bash"):
        prefix = "" if task is None else f"TASK_ID={task} "
        self.send(prefix + shell + " -c 'echo TARGET=${TEST_HOST:-local}!'\r")
        self.expect(f"TARGET={host}!")

    def finish(self):
        self.control("exit")
        self.wait_exit()

    def wait_exit(self, code=0):
        for _ in range(100):
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.pid = None
                if os.waitstatus_to_exitcode(status) != code:
                    raise AssertionError(f"expected pxsh exit {code}, wait status={status}")
                return
            time.sleep(0.03)
        raise AssertionError("pxsh failed to exit")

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
        # Keep the mock server's Bash separate from the client's private mount.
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

    def open_host(self, host):
        term = Terminal(self.cwd, self.env, host)
        self.addCleanup(term.close)
        term.expect(f"<{host}-ready>")
        term.check_shell(host)
        return term

    def test_default_host_precedence(self):
        self.env["PXSH_DEFAULT"] = "gpu"
        for args, host in (((), "gpu"), (("dev",), "dev")):
            with self.subTest(args=args):
                term = Terminal(self.cwd, self.env, *args)
                self.addCleanup(term.close)
                term.expect(f"<{host}-ready>")
                term.check_shell(host)
                term.finish()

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
                            (None, ("local",)), (None, ("run", "--path", "local"))):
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
            term.control("switch", "Select target.*> ")
            term.send(selection + "\r")
            term.expect(rf"\[pxsh\] {host}\b")
            term.check_shell("" if host == "local" else host)
        term.finish()

    def test_help(self):
        help_text = self.cli("--help").stdout.decode()
        for fragment in ("pxsh [HOST]", "pxsh run HOST [PROGRAM [ARGS...]]",
                         "--scope", "--path", "--follow", "--adapter", "pxsh forget"):
            self.assertIn(fragment, help_text)
        self.assertRegex(help_text, r"pxsh exec \[-t\s*\|\s*-T\] HOST 'COMMAND'")
        self.assertNotRegex(help_text, r"pxsh (?:\[?enter|use|scopes)\b|HOST -- PROGRAM|[\u4e00-\u9fff]")

    def test_removed_and_incomplete_commands_never_start_ssh(self):
        self.env["PXSH_DEFAULT"] = "dev"
        called = self.root / "bin/ssh.called"
        (self.root / "bin/ssh").write_text('#!/bin/sh\ntouch "$0.called"\nexit 1\n')
        for args in [("enter",), ("use",), ("enter", "dev"), ("use", "--path", "dev"),
                     ("run",), ("run", "--path"), ("run", "--path", "--follow", "dev"),
                     ("--follow", "run", "--path", "dev"), ("--path", "dev"),
                     ("run", "--path", "dev", "--", "touch", "unexpected")]:
            with self.subTest(args=args):
                term = Terminal(self.cwd, self.env, *args)
                self.addCleanup(term.close)
                term.wait_exit(code=125)
                self.assertFalse(called.exists())
        self.cli("run", "--path", stdin=b"touch unexpected\n", code=125)
        self.assertFalse(called.exists())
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
        # A shim invoked as bash must fail if its session is missing.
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
        term.expect("retry.*exit> ")
        term.send("touch unexpected\r")
        term.expect("retry.*exit> ")
        self.assertFalse((self.cwd / "unexpected").exists())
        term.send("retry\r")
        term.expect("offline: connection failed")
        term.expect("retry.*exit> ")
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
        term.expect("retry.*exit> ")
        term.send("local\r")
        term.expect("standalone local Bash")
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
        result = self.cli("run", "--path", "local", "bash", "-c", "pwd")
        self.assertEqual(result.stdout.strip(), bytes(self.cwd))
        (self.root / "home/.ssh/config").write_text("Host dev\nHost local\n")
        self.cli("run", "--path", "local", "touch", "unexpected", code=125)
        self.assertFalse((self.cwd / "unexpected").exists())
        term = self.open_host("dev")
        term.control("switch local", "SSH config already defines Host local")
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
        # Capture the SSH arguments without interpreting Windows commands in Bash.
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
        term = Terminal(self.cwd, self.env, "dev")
        self.addCleanup(term.close)
        term.wait_exit()
        argv = args.read_bytes().split(b"\0")
        self.assertEqual(argv, [b"--", b"dev"])

    def test_forwarded_command_is_exact_ssh_payload(self):
        # Even syntax unknown to the client must reach the remote shell unmodified.
        ssh = self.root / "bin/ssh"
        ssh.write_text(r"""#!/usr/bin/python3
import os, sys
from pathlib import Path
Path(__file__).with_suffix(".args").write_bytes(b"\0".join(map(os.fsencode, sys.argv[1:])))
""")
        def payload(*args):
            self.cli("run", "--path", "dev", "bash", *args)
            argv = ssh.with_suffix(".args").read_bytes().split(b"\0")
            self.assertIn(b"RemoteCommand=none", argv)
            self.assertIn(b"BatchMode=yes", argv)
            self.assertIn(b"-T", argv)
            return argv[argv.index(b"--") + 1:]

        for script in ("hostname", r"""Get-Item 'D:\My Project' | Select-Object Name""",
                       "echo %USERNAME%", "  echo '$HOME'\nexit 2\n", "bash -lc 'hostname'"):
            for flags in (("-lc",), ("-c",), ("-l", "-c", "--")):
                self.assertEqual(payload(*flags, script), [b"dev", script.encode()])
        for flags in ((), ("-s",), ("-li",)):
            self.assertEqual(payload(*flags), [b"dev"])

    def test_forwarded_default_shell(self):
        # Make an implicit remote bash fail, even if the test machine has one.
        bash = self.root / "server/bash"
        bash.write_text("#!/bin/sh\nexit 99\n")
        self.env["TEST_SHELL"] = "/bin/sh"
        prefix = ("run", "--path", "dev", "bash")
        result = self.cli(*prefix, "-lc", 'printf "%s" "$TEST_HOST"; exit 28', code=28)
        self.assertEqual(result.stdout, b"dev")
        result = self.cli(*prefix, "-c", 'printf "%s|%s" "$0" "$1"', "tool", "x' $HOME")
        self.assertEqual(result.stdout, b"tool|x' $HOME")
        self.cli(*prefix, "-c", "", stdin=b"exit 19\n")
        for flags in ((), ("-s",)):
            self.cli(*prefix, *flags, stdin=b"exit 19\n", code=19)
        self.cli(*prefix, "-lc", "bash -c 'exit 1'", code=99)

    def test_exec_tty_selection(self):
        flags = self.root / "ssh.flags"
        self.env["TEST_SSH_FLAGS"] = str(flags)
        for options, fd, expected in [((), None, "-tt"), (("-T",), None, "-T"),
                                      ((), 0, "-T"), ((), 1, "-T"), ((), 2, "-T")]:
            with self.subTest(options=options, redirect=fd):
                flags.write_text("")
                term = Terminal(self.cwd, self.env, "exec", *options, "dev", "true", redirect=fd)
                self.addCleanup(term.close)
                term.wait_exit()
                self.assertEqual(flags.read_text().splitlines(), [expected])
        flags.write_text("")
        self.cli("exec", "dev", "true")
        self.cli("exec", "-t", "dev", "true")
        self.assertEqual(flags.read_text().splitlines(), ["-T", "-tt"])

    def test_forwarded_bash_tty_selection(self):
        flags = self.root / "ssh.flags"
        self.env["TEST_SSH_FLAGS"] = str(flags)
        for option, fd in [("-c", None), ("-lc", None), ("-c", 0), ("-c", 1), ("-c", 2)]:
            with self.subTest(option=option, redirect=fd):
                flags.write_text("")
                term = Terminal(self.cwd, self.env, "run", "--path", "dev", "bash",
                                option, "true", redirect=fd)
                self.addCleanup(term.close)
                term.wait_exit()
                # The connection probe never requests a terminal.
                self.assertEqual(flags.read_text().splitlines(), ["-T", "-tt" if fd is None else "-T"])
        flags.write_text("")
        self.cli("run", "--path", "dev", "bash", "-c", "true")
        self.assertEqual(flags.read_text().splitlines(), ["-T", "-T"])

    def test_forwarded_bash_window_resize(self):
        script = """import os, signal
def resized(*args):
    print("SIZE=%dx%d!" % os.get_terminal_size(0), flush=True)
signal.signal(signal.SIGWINCH, resized)
print("RESIZE-READY!", flush=True)
input()
"""
        term = Terminal(self.cwd, self.env, "run", "--path", "dev", "bash", "-c",
                        "exec python3 -c " + shlex.quote(script))
        self.addCleanup(term.close)
        term.expect("RESIZE-READY!")
        for rows, cols in ((33, 97), (48, 120)):
            fcntl.ioctl(term.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
            term.expect(f"SIZE={cols}x{rows}!")
        term.send("\r")
        term.wait_exit()

    def test_run_and_exec_have_distinct_entry_points(self):
        # exec runs remotely. run starts the program locally and forwards Bash calls.
        remote = self.cli("exec", "dev", "pwd")
        local = self.cli("run", "--path", "dev", "/bin/pwd")
        self.assertEqual(remote.stdout.strip(), bytes(self.root / "dev"))
        self.assertEqual(local.stdout.strip(), bytes(self.cwd))
        self.cli("exec", "dev", "--", "true", code=125)

    def test_run_preserves_program_options(self):
        config = str(self.root / "home/.ssh/config")
        flags = ("--path", "-F", config, "--scope", "TASK_ID")
        args = ("--scope", "OTHER", "--", "--follow", "--path", "-F", "absent", "", "two words")
        for prefix in (("run", *flags), (*flags, "run")):
            with self.subTest(prefix=prefix):
                result = self.cli(*prefix, "dev", "/usr/bin/printf", r"%s\0", *args)
                self.assertEqual(result.stdout, b"".join(a.encode() + b"\0" for a in args))

    def test_run_path(self):
        arg = """a b'"; $(echo wrong) $HOME"""
        result = self.cli("run", "--path", "dev", "pxsh-probe", arg)
        self.assertIn(b"ARG=" + arg.encode(), result.stdout)
        self.assertRegex(result.stdout, rb"PROBE=\d+@dev!")

    def test_run_pipes(self):
        payload = b"stdin\x00$HOME"
        script = '''printf '%s:' "$TEST_HOST"; cat; printf 'diagnostic' >&2; exit 41'''
        result = self.cli("run", "--path", "gpu", "bash", "-c", script,
                          stdin=payload, code=41)
        self.assertEqual(result.stdout, b"gpu:" + payload)
        self.assertIn(b"diagnostic", result.stderr)

    def test_run_failed_probe(self):
        self.cli("run", "--path", "offline", "touch", "unexpected", code=125)
        self.assertFalse((self.cwd / "unexpected").exists())
        self.assertEqual(list((self.root / "rt/pxsh").glob("*")), [])

    def test_agent_bash_controls_are_scoped(self):
        config = self.root / "custom config"
        config.write_text("Host dev\nHost only-in-custom-config\n")
        # One local agent starts a new Bash process for every command.
        agent = r'''
import os, subprocess
def call(thread, *args, code=0):
    env = dict(os.environ, CODEX_THREAD_ID=thread)
    result = subprocess.run(["bash", *args], env=env, capture_output=True, text=True)
    assert result.returncode == code, result
    return result.stdout

probe = 'echo "${TEST_HOST:-local}"'
first = call("alpha", "-c", "pxsh status")
assert first.endswith("@1  alpha  dev  [current]\n"), first
assert call("beta", "-c", probe) == "dev\n"
hosts = call("alpha", "--noprofile", "-l", "-c", "pxsh list")
assert "only-in-custom-config" in hosts and "gpu" not in hosts, hosts
call("alpha", "-lc", "pxsh switch local")
assert call("alpha", "-c", probe) == "local\n"
assert call("beta", "-c", probe) == "dev\n"
call("alpha", "-c", "--", "pxsh switch -")
call("alpha", "-c", "pxsh switch offline", code=125)
assert call("alpha", "-c", probe) == "dev\n"
call("beta", "-c", "pxsh switch local")
call("beta", "-c", "pxsh switch dev")
call("alpha", "-c", "pxsh switch --id beta local")
assert call("alpha", "-c", probe) == "dev\n"
assert call("beta", "-c", probe) == "local\n"
call("alpha", "-c", "pxsh switch @2 dev")
for thread in ("alpha", "beta"):
    print(call(thread, "-l", "-c", "pxsh status"), end="")
'''
        result = self.cli("-F", config, "--scope", "CODEX_THREAD_ID", "run",
                          "--path", "dev", sys.executable, "-c", agent)
        # Same target for every row. Only the caller's ID determines the marker.
        self.assertEqual(result.stdout, (
            b"Scope  CODEX_THREAD_ID\n@0  default  dev\n@1  alpha  dev  [current]\n@2  beta  dev\n"
            b"Scope  CODEX_THREAD_ID\n@0  default  dev\n@1  alpha  dev\n@2  beta  dev  [current]\n"
        ))

    def test_agent_absolute_bash_switch(self):
        self.strict_or_skip()
        agent = r'''
import subprocess
for command in ("pxsh switch dev", "pxsh status", "pxsh switch local", "pxsh status"):
    subprocess.run(["/bin/bash", "-lc", command], check=True)
'''
        result = self.cli("run", "local", sys.executable, "-c", agent)
        self.assertEqual(result.stdout, b"dev\ndev\nlocal\nlocal\n")

    def test_agent_switch_uses_local_ssh_helpers(self):
        # OpenSSH invokes ProxyCommand via SHELL. A switch from dev to gpu
        # must not launch the new connection's local helper on dev.
        ssh = self.root / "bin/ssh"
        helper = r"""
if host == "gpu" and cmd == ["exit 0"]:
    import subprocess
    output = subprocess.check_output([os.environ["SHELL"], "-c", 'echo "${TEST_HOST:-local}"'])
    if output != b"local\n":
        sys.exit(1)
"""
        ssh.write_text(SSH.replace('if host == "offline":', helper + 'if host == "offline":'))
        result = self.cli("run", "--path", "dev", "bash", "-lc", "pxsh switch gpu")
        self.assertEqual(result.stdout, b"gpu\n")

    def test_agent_shell_expressions_stay_remote(self):
        # A remote executable makes accidental interception visible in stdout.
        remote = self.root / "server/pxsh"
        remote.write_text("#!/bin/sh\nprintf '%s:%s\\n' \"$TEST_HOST\" \"$*\"\n")
        remote.chmod(0o700)
        for script, expected in [
            ('echo pxsh status "$TEST_HOST"', b"pxsh status dev\n"),
            ("pxsh switch local && echo done", b"dev:switch local\ndone\n"),
            ("pxsh status | cat", b"dev:status\n"),
            ('pxsh switch "$(echo local)"', b"dev:switch local\n"),
            ("pxsh switch local\necho done", b"dev:switch local\ndone\n"),
            ("pxsh exec dev hostname", b"dev:exec dev hostname\n"),
            ("pxsh run local app", b"dev:run local app\n"),
        ]:
            with self.subTest(script=script):
                result = self.cli("run", "--path", "dev", "bash", "-c", script)
                self.assertEqual(result.stdout, expected)
        result = self.cli("run", "--path", "dev", "bash", "-s", stdin=b"pxsh status\n")
        self.assertEqual(result.stdout, b"dev:status\n")

    def run_shell(self, *flags):
        term = Terminal(self.cwd, self.env, "run", *flags, "dev")
        self.addCleanup(term.close)
        term.expect(r"\[pxsh\] dev\b")
        term.send("echo LOCAL=$PWD/$PXSH_SESSION!\r")
        term.expect("LOCAL=" + re.escape(str(self.cwd)) + "/!")
        return term

    def test_run_local_shell_and_live_agent(self):
        term = self.run_shell("--path")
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

    def test_run_shell_absolute_bash(self):
        self.strict_or_skip()
        term = self.run_shell()
        term.send("/bin/bash -c 'echo ABS=\"$TEST_HOST\"!'\r")
        term.expect("ABS=dev!")
        term.send("exit\r")
        term.wait_exit()

    def test_scope_bindings_and_default(self):
        term = self.run_shell("--path", "--scope", "TASK_ID")
        term.control("scope", r"Scope\s+TASK_ID")
        for task in (None, ""):
            term.check_target("dev", task)
        # Concurrent first use of the same value allocates only one number.
        term.send("for i in 1 2 3 4; do TASK_ID=alpha bash -c 'echo TARGET=$TEST_HOST!' & done; wait\r")
        for _ in range(4):
            term.expect("TARGET=dev!")
        term.check_target("dev", "beta")
        term.control("status", r"@0\s+default\s+dev  \[current\]")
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
        term.control("switch @0 gpu", r"\[pxsh\] gpu\b")
        term.check_target("gpu")
        term.check_target("local", "gamma")
        term.control("scope off", r"Scope\s+off")
        term.check_target("gpu", "alpha")
        term.control("switch dev", r"\[pxsh\] dev\b")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.check_target("dev", "gamma")
        term.finish()

    def test_scope_picker_and_terminal_isolation(self):
        a = self.run_shell("--path")
        b = self.run_shell("--path")
        for term in (a, b):
            term.control("scope TASK_ID", r"Scope\s+TASK_ID")
            term.check_target("dev", "alpha")
        a.control("switch", "Select scope.*> ")
        a.send("1\r")
        a.expect("Select target.*> ")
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
        term = self.run_shell()
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.check_target("dev", "alpha", "/bin/bash")
        term.control("switch @1 gpu", r"@1\s+alpha\s+gpu")
        term.check_target("gpu", "alpha", "/bin/bash")
        term.check_target("dev", "beta", "/bin/bash")
        term.finish()

    def test_interactive_switch_by_scope_value(self):
        term = self.run_shell("--path", "--scope", "TASK_ID")
        term.control("switch local", r"\[pxsh\] local\b")
        term.control("switch --id foo dev", r"@1\s+foo\s+dev")
        term.check_target("dev", "foo")
        term.check_target("local", "bar")
        term.control("switch --id foo gpu", r"@1\s+foo\s+gpu")
        term.check_target("gpu", "foo")
        term.check_target("local")
        term.finish()

    def test_scope_at_service_start(self):
        cfg = self.root / "home/.ssh/config"
        term = Terminal(self.cwd, self.env, "--scope", "TASK_ID", "-F", str(cfg),
                        "run", "--path", "dev", "pxsh-probe")
        self.addCleanup(term.close)
        pid = term.expect(r"READY=(\d+)!").group(1).decode()

        def task(name, host):
            term.send(f"task {name}\r")
            term.expect(f"PROBE={pid}@{host}!")

        task("alpha", "dev")
        task("beta", "dev")
        term.control("scope", r"@2\s+beta\s+dev")
        term.control("switch @1", "Select target.*> ")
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

    def start_service(self, host, *program, follow=False, adapter=None):
        before = set(self.runtime.glob("*"))
        flags = ["--follow"] if follow else []
        if adapter:
            flags.extend(["--adapter", adapter])
        proc = subprocess.Popen(
            [BINARY, "--scope", "TASK_ID", "run", *flags, "--path", host, *program],
            cwd=self.cwd, env=self.env, start_new_session=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(proc.communicate, timeout=6)
        self.addCleanup(proc.kill)

        def reply():
            self.assertTrue(select.select([proc.stdout], [], [], 6)[0], "Agent timed out")
            return os.read(proc.stdout.fileno(), 1024)

        ready = reply()
        match = re.fullmatch(rb"READY=(\d+)!\n", ready)
        self.assertIsNotNone(match, ready)
        pid = match.group(1).decode()
        if follow:
            # Wait until the launcher has exited and pxsh has adopted the child.
            for _ in range(300):
                if f"PPid:\t{proc.pid}\n" in Path(f"/proc/{pid}/status").read_text():
                    break
                time.sleep(.01)
            else:
                self.fail("pxsh did not adopt the background process")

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

    def test_forget_stable_numbers_and_history(self):
        proc, directory, task = self.start_service("dev", "pxsh-probe")
        task("alpha", "dev")
        task("beta", "dev")
        self.cli("switch", "@1", "gpu")
        self.cli("switch", "@2", "local")
        for args in [("@0",), ("@00",), ("1",), ("@",), ("--id", ""), ("--id", "a b"), ()]:
            self.cli("forget", *args, code=125)
        self.assertEqual(self.cli("forget", "@1").stdout, b"forgot @1\n")
        self.cli("switch", "@1", "gpu", code=125)
        task("beta", "local")
        self.env["TASK_ID"] = "beta"
        self.assertIn(b"@2  beta  local  [current]", self.cli("status").stdout)
        self.cli("switch", "@2", "-")
        task("beta", "dev")
        self.cli("switch", "@0", "local")
        task("alpha", "local")
        self.cli("switch", "@3", "-", code=125)
        self.cli("forget", "@1")
        self.assertIn(b"@3  alpha  local", self.cli("status").stdout)
        self.cli("forget", "--id", "beta")
        self.cli("forget", "--id", "beta")
        self.assertNotIn(b"beta", self.cli("status").stdout)
        self.cli("forget", "--id", "alpha")
        task("beta", "local")
        self.assertIn(b"@4  beta  local", self.cli("status").stdout)
        self.stop_service(proc, directory)

    def test_forget_bash_control_and_inflight(self):
        program = r"""
import os, subprocess, time
from pathlib import Path
os.environ["TASK_ID"] = "alpha"
def call(script):
    return subprocess.check_output(["bash", "-lc", script], text=True)
assert "gpu" in call("pxsh switch gpu")
done = Path("done").resolve()
ready = Path("ready").resolve()
job = subprocess.Popen(["bash", "-c", f'touch "{ready}"; while ! test -f "{done}"; do sleep 0.01; done; echo "$TEST_HOST"'], stdout=subprocess.PIPE)
try:
    for _ in range(200):
        if ready.exists(): break
        time.sleep(.01)
    assert ready.exists()
    assert "forgot @1" in call("pxsh forget --id alpha")
    assert "scope not found" in call("pxsh forget @1")
    assert call('echo "$TEST_HOST"') == "dev\n"
    assert "@2  alpha  dev" in call("pxsh status")
    assert subprocess.check_output(["bash", "-c", "pxsh forget @2 && echo remote"]) == b"remote\n"
    assert "forgot @2" in call("pxsh forget @2")
finally:
    done.touch()
assert job.communicate(timeout=2) == (b"gpu\n", None)
"""
        # Compound commands must run remotely. Install a harmless mock there.
        mock = self.root / "server/pxsh"
        mock.write_text("#!/bin/sh\nexit 0\n")
        mock.chmod(0o700)
        self.cli("--scope", "TASK_ID", "run", "--path", "dev", sys.executable, "-c", program)

    def test_forget_terminal(self):
        term = self.run_shell("--path", "--scope", "TASK_ID")
        term.control("switch --id abc gpu", "@1  abc  gpu")
        term.control("switch --id def local", "@2  def  local")
        term.control("forget @0", "cannot forget")
        term.control("forget @1", "forgot @1")
        term.control("switch @1", "invalid scope number")
        term.control("switch @2", "Select target")
        term.send("gpu\r")
        term.expect("@2  def  gpu")
        term.control("forget --id def", "forgot @2")
        term.finish()

    def adapter_program(self, body):
        path = self.root / "adapter with spaces"
        path.write_text("#!/usr/bin/python3\nimport os, sys, time\nfrom pathlib import Path\n"
                        "assert sys.stdin.read() == ''\n"
                        "print('adapter log', file=sys.stderr, flush=True)\n"
                        "Path('adapter.pid').write_text(str(os.getpid()))\n" + body)
        path.chmod(0o700)
        return str(path)

    def wait_until(self, check):
        for _ in range(300):
            if check():
                return
            time.sleep(.01)
        self.fail("condition did not become true")

    def test_adapter_pty_and_absolute_bash(self):
        self.strict_or_skip()
        adapter = self.adapter_program(r"""
while not Path("go").exists(): time.sleep(.01)
print('{"event":"forget","id":"alpha"}', flush=True)
""")
        term = self.run_shell("--scope", "TASK_ID", "--adapter", adapter)
        term.control("switch --id alpha gpu", "@1  alpha  gpu")
        term.check_target("gpu", "alpha", "/bin/bash")
        directory, = self.runtime.iterdir()
        (self.cwd / "go").touch()
        self.wait_until(lambda: "alpha" not in (directory / "state").read_text())
        term.check_target("dev", "alpha", "/bin/bash")
        term.send("TASK_ID=alpha /bin/bash -c 'pxsh forget @2'\r")
        term.expect("forgot @2")
        term.finish()

    def test_adapter_events(self):
        adapter = self.adapter_program(r"""
while not Path("go").exists(): time.sleep(.01)
for line in [b'bad json', b'\xff', b'null', b'{"event":"other","id":"keep"}',
             b'{"event":"forget","id":7}', b'{"event":"forget","id":"ke"}',
             b'{"event":"forget","id":"keep"} trailing',
             b'x'*20000+b'{"event":"forget","id":"keep"}']:
    os.write(1, line + b'\n')
os.write(1, b'{"id":"\\u4f60\\u597d","ev')
time.sleep(.05)
os.write(1, b'ent":"forget"}\r\n{"event":"forget","id":"gone"}\n')
os.write(1, b'{"event":"forget","id":"gone"}\n{"event":"forget","id":"sentinel"}\n')
os.write(1, b'{"event":"forget","id":"keep"')
sys.exit(42)
""")
        proc, directory, task = self.start_service("dev", "pxsh-probe", adapter=adapter)
        for name in ["keep", "7", "你好", "gone", "sentinel"]:
            self.cli("switch", "--id", name, "gpu")
        (self.cwd / "go").touch()
        self.wait_until(lambda: b"sentinel" not in self.cli("status").stdout)
        pid = int((self.cwd / "adapter.pid").read_text())
        self.wait_until(lambda: not Path(f"/proc/{pid}").exists())
        self.assertEqual(self.cli("status").stdout,
                         b"Scope  TASK_ID\n@0  default  dev  [current]\n@1  keep  gpu\n@2  7  gpu\n")
        task("gone", "dev")
        task("keep", "gpu")
        out, err = proc.communicate(b"quit\n", timeout=5)
        self.assertEqual((out, proc.returncode), (b"", 0))
        self.assertIn(b"adapter log", err)
        self.assertFalse(directory.exists())

    def test_adapter_does_not_extend_follow(self):
        adapter = self.adapter_program(r"""
while not Path("go").exists(): time.sleep(.01)
print('{"event":"forget","id":"alpha"}', flush=True)
time.sleep(60)
""")
        launch = "import subprocess; subprocess.Popen(['pxsh-probe'], start_new_session=True)"
        proc, directory, task = self.start_service("local", sys.executable, "-c", launch,
                                                   follow=True, adapter=adapter)
        self.cli("switch", "--id", "alpha", "gpu")
        task("alpha", "gpu")
        (self.cwd / "go").touch()
        self.wait_until(lambda: b"alpha" not in self.cli("status").stdout)
        task("alpha", "local")
        pid = int((self.cwd / "adapter.pid").read_text())
        self.assertTrue(Path(f"/proc/{pid}").exists())
        self.stop_service(proc, directory)
        self.assertFalse(Path(f"/proc/{pid}").exists())
        args = ("--scope", "TASK_ID", "--adapter", adapter, "--follow", "run", "--path", "local")
        self.cli(*args, "/bin/true", code=125)
        self.cli(*args, "/bin/sh", "-c", "exit 42", code=42)

    def test_adapter_failure_and_follow_status(self):
        adapter = self.adapter_program("sys.exit(41)\n")
        script = "import subprocess; subprocess.Popen(['/bin/sh', '-c', 'sleep .3; exit 17'], start_new_session=True)"
        self.cli("--scope", "TASK_ID", "--follow", "run", "--adapter", adapter, "--path",
                 "local", sys.executable, "-c", script, code=17)

    def test_adapter_signal_cleanup(self):
        adapter = self.adapter_program("time.sleep(60)\n")
        proc, directory, _ = self.start_service("dev", "pxsh-probe", adapter=adapter)
        path = self.cwd / "adapter.pid"
        self.wait_until(lambda: path.exists() and path.read_text())
        pid = int(path.read_text())
        proc.terminate()
        proc.communicate(timeout=3)
        self.assertEqual(proc.returncode, 143)
        self.assertFalse(Path(f"/proc/{pid}").exists())
        self.assertFalse(directory.exists())

    def test_adapter_lock_contention_and_shutdown(self):
        adapter = self.adapter_program(r"""
for name in ("alpha", "beta"):
    while not Path(name).exists(): time.sleep(.01)
    print('{"event":"forget","id":"' + name + '"}', flush=True)
    Path(name + ".sent").touch()
time.sleep(60)
""")
        launch = "import subprocess; subprocess.Popen(['pxsh-probe'], start_new_session=True)"
        for follow in (False, True):
            with self.subTest(follow=follow):
                program = (sys.executable, "-c", launch) if follow else ("pxsh-probe",)
                proc, directory, task = self.start_service("dev", *program, follow=follow, adapter=adapter)
                task("alpha", "dev")
                task("beta", "dev")
                for name in ("alpha", "beta"):
                    with (directory / "update").open("r+") as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX)
                        (self.cwd / name).touch()
                        marker = self.cwd / (name + ".sent")
                        self.wait_until(marker.exists)
                        time.sleep(.08)
                        self.assertIn(name.encode(), self.cli("status").stdout)
                        marker.unlink()
                        (self.cwd / name).unlink()
                        if name == "beta":
                            self.stop_service(proc, directory)
                    if name == "alpha":
                        self.wait_until(lambda: b"alpha" not in self.cli("status").stdout)

    def test_adapter_uses_own_session(self):
        adapter = self.adapter_program(r"""
while not Path("go").exists(): time.sleep(.01)
print('{"event":"forget","id":"same"}', flush=True)
""")
        a, first, task_a = self.start_service("dev", "pxsh-probe", adapter=adapter)
        b, second, task_b = self.start_service("dev", "pxsh-probe")
        task_a("same", "dev")
        task_b("same", "dev")
        (self.cwd / "go").touch()
        self.wait_until(lambda: "same" not in (first / "state").read_text())
        self.assertIn("same", (second / "state").read_text())
        self.stop_service(a, first)
        self.stop_service(b, second)

    def test_adapter_arguments(self):
        adapter = self.adapter_program("pass\n")
        for args in [("--adapter", adapter), ("--scope", "TASK_ID", "--adapter", "missing"),
                     ("--scope", "off", "--adapter", adapter),
                     ("--scope", "TASK_ID", "--adapter", adapter, "--adapter", adapter)]:
            self.cli(*args, "run", "--path", "local", "/bin/true", code=125)
        self.assertFalse((self.cwd / "adapter.pid").exists())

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
        term = self.run_shell("--path")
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

        # The current terminal wins even if the service has the same scope name and number.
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
        for args in [("status",), ("switch", "@1", "gpu"), ("switch", "--id", "alpha", "gpu"),
                     ("forget", "@1"), ("forget", "--id", "alpha")]:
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
        term = self.run_shell("--path")
        expired, = set(self.runtime.iterdir()) - {directory}
        term.finish()
        self.env["PXSH_SESSION_DIR"] = str(expired)
        self.cli("status", code=125)
        self.cli("switch", "@1", "gpu", code=125)
        task("alpha", "dev")
        self.stop_service(proc, directory)

    def test_auto_service_uses_scope_value_without_registering_on_status(self):
        proc, directory, task = self.start_service("local", "pxsh-probe")
        # State left by a crash lacks a live lock and must not count as another service.
        stale = self.runtime / "stale"
        stale.mkdir(mode=0o700)
        (stale / "live").touch()
        shutil.copyfile(directory / "state", stale / "state")
        self.env["TASK_ID"] = "alpha"
        first = self.cli("status").stdout
        self.assertNotIn(b"alpha", first)
        self.assertIn(b"@0  default  local  [current]", first)
        self.assertEqual(self.cli("switch", "gpu").stdout, b"@1  alpha  gpu\n")
        task("alpha", "gpu")
        task("beta", "local")
        status = self.cli("status").stdout
        self.assertEqual(status.count(b"[current]"), 1)
        self.assertIn(b"@1  alpha  gpu  [current]", status)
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
                run = ("--follow", "run", *flags, "local")
                self.cli(*run, "/bin/true", code=125)
                self.cli(*run, "/bin/sh", "-c", "exit 42", code=42)
                self.assertEqual(list((self.root / "rt/pxsh").iterdir()), [])

    def test_scope_invalid_arguments(self):
        for args in [("--scope",), ("--scope", "9ID", "run", "--path", "dev"),
                     ("--scope", "KEY", "exec", "dev", "echo unexpected")]:
            self.cli(*args, code=125)
        term = self.run_shell("--path")
        term.control("scope TASK_ID", r"Scope\s+TASK_ID")
        term.send("TASK_ID='bad value' bash -c 'echo TARGET=$TEST_HOST!' || echo RESULT=$?!\r")
        term.expect("RESULT=125!")
        term.check_target("dev", "first")
        term.control("status", r"@1\s+first\s+dev")
        term.finish()

    def test_independent_terminals(self):
        a = self.open_host("dev")
        b = self.open_host("gpu")
        # Ordinary shell input passes through.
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

    def test_removed_local_separator_leaves_shell_unchanged(self):
        term = self.open_host("dev")
        for cmd in ("local -- touch unexpected", "local --path -- touch unexpected"):
            with self.subTest(cmd=cmd):
                term.control(cmd, "pxsh:.*usage")
                term.check_shell("dev")
                self.assertFalse((self.cwd / "unexpected").exists())
        term.finish()

    def test_fragmented_switch_from_local_and_back(self):
        term = self.local_pane()
        term.check_shell("")
        for fragment in ("p", "xs", "h sw", "itch gpu"):
            term.send(fragment)
            time.sleep(.03)
        term.send("\r")
        term.expect(r"\[pxsh\] gpu\b")
        term.check_shell("gpu")
        term.control("switch local", r"\[pxsh\] local\b")
        term.check_shell("")
        term.finish()

    def test_shell_and_control_lines_in_one_write(self):
        term = self.open_host("dev")
        term.send("echo okay\rpxsh status\r")
        # Local status and remote shell output can arrive in either order.
        term.expect(r"(?s)(?=.*\nokay\r?\n)(?=.*\[pxsh\] dev\b)")
        term.finish()

    def test_controls_without_remote_pxsh(self):
        term = self.open_host("dev")
        term.send("PATH=/missing; command -v pxsh || printf 'NO-%s!\\n' PXSH\r")
        term.expect("NO-PXSH!")
        term.control("status", r"\[pxsh\] dev\b")
        term.control("list", r"\blocal\b")
        term.expect(r"\bdev\s+gpu\s+offline\b")
        term.control("help", r"\bswitch\b")
        term.check_shell("dev")
        term.finish()

    def test_only_standalone_control_lines_are_intercepted(self):
        term = self.open_host("dev")
        term.send("function pxsh { printf 'REMOTE=<%s>\\n' \"$*\"; }\r")
        term.send(" pxsh status\r")
        term.expect("REMOTE=<status>")
        term.send("pxsh run dev app\r")
        term.expect("REMOTE=<run dev app>")
        term.send("echo pxsh status\r")
        term.expect(r"\r?\npxsh status\r?\n")
        term.send("printf 'ARG=<%s>\\n' 'pxsh switch gpu'\r")
        term.expect("ARG=<pxsh switch gpu>")
        term.control("status", r"\[pxsh\] dev\b")
        term.check_shell("dev")
        term.finish()

    def test_local_launch_requires_confirmation(self):
        term = self.open_host("dev")
        for answer in ("", "n"):
            term.control("local --path touch unexpected", "Start locally.*y/N")
            term.send(answer + "\r")
            term.expect("<dev-ready>")
            term.check_shell("dev")
            self.assertFalse((self.cwd / "unexpected").exists())
        term.finish()

    def test_launch_requires_a_fresh_confirmation(self):
        term = self.open_host("dev")
        term.send("pxsh local --path touch unexpected\ry\r")
        term.expect("Start locally.*y/N")
        term.send("n\r")
        term.check_shell("dev")
        term.control("local --path touch unexpected " + "x" * 4096, "command too long")
        term.check_shell("dev")
        self.assertFalse((self.cwd / "unexpected").exists())
        term.finish()

    def test_bracketed_paste_is_literal(self):
        term = self.open_host("dev")
        term.send("printf 'PASTE-%s!\\n' ready; read -r a; read -r b; read -r c; "
                  "printf 'PASTE=<%s>\\n' \"$b\"\r")
        term.expect("PASTE-ready!")
        term.send("\x1b[200~\rpxsh switch gpu\r\x1b[201~\r")
        term.expect("PASTE=<pxsh switch gpu>")
        term.control("status", r"\[pxsh\] dev\b")
        term.finish()

    def test_alternate_screen_is_literal(self):
        term = self.open_host("dev")
        term.send("printf '\\033[?1049h'; read -r line; "
                  "printf 'FULL=<%s>\\033[?1049l\\n' \"$line\"\r")
        term.expect(r"\x1b\[\?1049h")
        term.send("pxsh switch gpu\r")
        term.expect(r"FULL=<pxsh switch gpu>\x1b\[\?1049l")
        term.control("status", r"\[pxsh\] dev\b")
        term.finish()

    def strict_or_skip(self):
        check = subprocess.run([BINARY, "doctor"], cwd=self.cwd, env=self.env,
                               capture_output=True, timeout=5)
        if check.returncode == 1 and b"strict mode unavailable:" in check.stderr:
            self.skipTest("Namespaces unavailable for the current user: " + check.stderr.decode())
        self.assertEqual(check.returncode, 0, check)
        self.assertIn(b"[OK] OpenSSH configuration (strict mode)", check.stdout)

    def test_doctor_strict_config(self):
        self.strict_or_skip()
        # Fail only when the actual Bash bind mount is visible to ssh.
        self.env["PXSH_BINARY"] = str(BINARY)
        (self.root / "bin/ssh").write_text(r'''#!/usr/bin/python3
import os, sys
assert sys.argv[1:] == ["-G", "-T", "-o", "CanonicalizeHostname=no", "--", "127.0.0.1"]
assert os.environ["SHELL"] == "/bin/false"
print("private config dump")
if os.path.samefile("/bin/bash", os.environ["PXSH_BINARY"]):
    print("Bad owner or permissions on /etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf", file=sys.stderr)
    sys.exit(255)
''')
        result = self.cli("doctor")
        self.assertIn(b"[OK] private mounts and Bash paths", result.stdout)
        self.assertNotIn(b"[OK] OpenSSH configuration", result.stdout)
        self.assertNotIn(b"private config dump", result.stdout + result.stderr)
        self.assertIn(b"[WARN]", result.stderr)
        self.assertIn(b"ownership mismatch", result.stderr)
        self.assertIn(b"20-systemd-ssh-proxy.conf", result.stderr)
        self.assertIn(b"pxsh -F ~/.ssh/config run", result.stderr)

    def test_doctor_timeout(self):
        self.strict_or_skip()
        (self.root / "bin/ssh").write_text("#!/usr/bin/python3\nimport time\ntime.sleep(30)\n")
        result = self.cli("doctor", code=1)
        self.assertIn(b"ssh -G timed out", result.stderr)

    def test_doctor_config_errors(self):
        self.strict_or_skip()
        ssh = self.root / "bin/ssh"
        for error, probes in [
            ("Bad owner or permissions on /etc/ssh/ssh_config.d/example.conf", 2),
            ("Bad owner or permissions on /home/user/.ssh/config", 1),
            ("Bad configuration option: Typo", 1),
        ]:
            with self.subTest(error=error):
                log = self.cwd / "checks"
                log.write_text("")
                ssh.write_text("#!/usr/bin/python3\nimport sys\n"
                               "with open('checks', 'a') as f: f.write('x')\n"
                               f"sys.exit({error!r})\n")
                result = self.cli("doctor", code=1)
                self.assertEqual(log.read_text(), "x" * probes)
                self.assertIn(error.encode(), result.stderr)
                self.assertNotIn(b"Suggested:", result.stderr)
                self.assertNotIn(b"ownership mismatch", result.stderr)

    def test_doctor_explicit_config(self):
        self.strict_or_skip()
        config = self.root / "custom config"
        config.write_text("Host *\n  User test\n")
        (self.root / "bin/ssh").write_text(
            "#!/usr/bin/python3\nimport sys\n"
            "open('checked', 'x').close()\n"
            f"assert sys.argv[sys.argv.index('-F') + 1] == {str(config)!r}\n"
            "assert '-G' in sys.argv\n")
        result = self.cli("-F", str(config), "doctor")
        self.assertIn(b"[OK] OpenSSH configuration (strict mode)", result.stdout)
        self.assertNotIn(b"[WARN]", result.stderr)

    def test_doctor_missing_ssh(self):
        self.env["PATH"] = str(self.cwd)
        result = self.cli("doctor", code=1)
        self.assertIn(b"ssh not found in PATH", result.stderr)
        self.assertNotIn(b"[OK] OpenSSH", result.stdout)

    def test_absolute_path(self):
        self.strict_or_skip()
        original = os.stat("/bin/bash")
        for bash in ("/bin/bash", "/usr/bin/bash", "bash"):
            if bash.startswith("/") and not Path(bash).exists():
                continue
            r = self.cli("run", "dev", bash, "-c",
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
        term = self.open_host("dev")
        term.start_local("pxsh-probe")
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
        term = self.open_host("dev")
        term.send("export FOO=pxsh_test_1\r")
        term.expect("<dev-ready>")
        term.control("switch", "Select target.*> ")
        term.send("2\r")
        term.expect(r"\[pxsh\] gpu\b")
        term.check_shell("gpu")
        term.control("switch -", r"\[pxsh\] dev\b")
        term.send("printf 'bar-%s!\\n' \"$FOO\"\r")
        term.expect("bar-pxsh_test_1!")
        term.finish()

    def test_switch_local_preserves_both_shells(self):
        term = self.open_host("dev")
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
        result = self.cli("-F", str(config), "run", "--path", "dev", "bash", "-c", "pwd")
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
        result = self.cli("run", "gpu", "wrapped-app")
        self.assertEqual(result.stdout, f"launcher={self.cwd}\nremote=gpu".encode())

    def local_pane(self):
        term = Terminal(self.cwd, self.env, "local")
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
        # A switch needs no keystroke and the final unterminated output must be visible.
        term.expect(r"\[pxsh\] gpu\b")
        term.send("printf 'FINAL=%s!' \"$TEST_HOST\"; exit\r")
        term.expect("FINAL=gpu!")
        term.wait_exit()

    def test_background_output(self):
        term = self.open_host("dev")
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
        term = self.open_host("dev")
        term.start_local("--path pxsh-probe")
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
