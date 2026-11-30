"""Linux end-to-end checks for a confirmed switch and resume, in a fresh PID namespace."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time

from demo_workflows import credentials
from test_picker import blocked_switch_in_dashboard, own_terminal, switch_in_dashboard

SCRIPTS = Path(__file__).resolve().parent
SESSIONS = ["018e17b0-f69a-7086-9841-a2e48acbe07b", "018e1898-3a66-7fca-bf21-07a6dd8d51fd"]


def eventually(probe, why, timeout=12):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        result = probe()
        if result:
            return result
        time.sleep(0.04)
    raise AssertionError(why)


class Fixture:
    def __init__(self, root, binary):
        self.root = root
        self.old_clients = []
        self.binary = binary
        self.main = root / "main"
        self.data = root / "registry"
        self.home = root / "user"
        self.fake = root / "fixture-codex"
        for directory in (self.main, self.home, self.data):
            directory.mkdir(mode=0o700)
        self.env = dict(HOME=str(self.home), PATH=os.defpath, TERM="xterm-256color",
                        CODEX_HOME=str(self.main), XSWAP_CODEX_HOME=str(self.main),
                        XSWAP_HOME=str(self.data), XSWAP_CODEX_BIN=str(self.fake),
                        XSWAP_STOP_CODEX="ask", TMPDIR=str(root))
        self.auth = {alias: credentials(alias) for alias in ("alpha", "beta")}
        self.main_auth = self.main / "auth.json"
        self.main_auth.write_text(json.dumps(self.auth["alpha"]))
        self.main_auth.chmod(0o600)
        backup = root / "accounts.backup"
        backup.write_text(json.dumps({
            "format": "codex-swap-account-backup", "schemaVersion": 1, "default": 1,
            "accounts": [dict(number=i, alias=name, auth=auth, enabled=True, shareHistory=False)
                         for i, (name, auth) in enumerate(self.auth.items(), 1)],
        }))
        backup.chmod(0o600)
        self.command("import", backup, "--json", check=True)
        self.registry = self.data / "accounts.json"

    def command(self, *args, check=False):
        return subprocess.run([self.binary, *args], cwd=self.root, env=self.env, check=check,
                              capture_output=True, text=True, timeout=20, stdin=subprocess.DEVNULL)

    def switch(self, args, prompt, answer, on_prompt=None):
        master, slave = pty.openpty()
        try:
            with subprocess.Popen([self.binary, *args], env=self.env, cwd=self.root, stdin=slave,
                                  stdout=slave, stderr=slave, preexec_fn=own_terminal) as child:
                output = bytearray()
                def poll():
                    for old in self.old_clients:
                        old.poll()  # PID 1 reaps its completed fixture clients.
                    if select.select([master], [], [], 0.1)[0]:
                        output.extend(os.read(master, 65536))
                    if prompt in output and not poll.answered:
                        poll.answered = True
                        if on_prompt:
                            on_prompt()
                        os.write(master, answer)
                    return child.poll() is not None
                poll.answered = False
                try:
                    try:
                        eventually(poll, "Timed out during switch", timeout=35)
                    except AssertionError as error:
                        raise AssertionError(bytes(output)) from error
                    while select.select([master], [], [], 0)[0]:
                        output.extend(os.read(master, 65536))
                    return child.returncode, output.decode(errors="replace")
                finally:
                    if child.poll() is None:
                        child.kill()
        finally:
            os.close(slave)
            os.close(master)


def start_session(fixture, name, session, tracked=True, restartable=False, *, binary=None, env=None, flags=(),
                  args=()):
    cwd = fixture.root / name
    cwd.mkdir()
    for flag in flags:
        (cwd / flag).touch()
    relative = Path("sessions/2026/11/29", f"rollout-2026-11-29T09-00-00-{session}.jsonl")
    rollout = fixture.main / relative
    rollout.parent.mkdir(parents=True, exist_ok=True)
    (fixture.main / "thread-writer-locks").mkdir(exist_ok=True)
    payload = {"id": session, "cwd": str(cwd), "source": "cli", "originator": "codex_cli_rs"}
    original = json.dumps({"timestamp": "2026-11-29T09:00:00Z", "type": "session_meta",
                           "payload": payload}) + "\n"
    rollout.write_text(original)
    (cwd / "rollout.path").write_text(str(relative))
    (cwd / "session.id").write_text(session)
    if not tracked:
        (cwd / "untracked").touch()
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    mode = "--restartable" if restartable else "--share-history"
    command = [binary or fixture.binary, "run", "alpha", mode]
    if restartable:
        command.extend(["--", "resume", session])
    elif args:
        command.extend(["--", *args])
    child = subprocess.Popen(command, env=env or fixture.env,
                             cwd=cwd, stdin=slave, stdout=slave, stderr=slave, preexec_fn=own_terminal)
    os.close(slave)
    try:
        eventually(lambda: (cwd / "started").exists() or child.poll() is not None,
                   "Test client did not signal readiness")
        if child.poll() is not None:
            raise AssertionError("Test client failed: " + os.read(master, 4096).decode(errors="replace"))
    except BaseException:
        child.kill()
        child.wait()
        os.close(master)
        raise
    fixture.old_clients.append(child)
    return child, master, cwd, rollout, original


def exercise(f):
    sessions = []
    try:
        f.command("add", "--alias", "alpha", check=True)
        # The previously installed supervisor keeps its registration when an
        # atomic upgrade replaces the xswap executable at the same path.
        installed = f.root / "installed-xswap"
        shutil.copy2(f.binary, installed)
        env_one = dict(f.env, VIRTUAL_ENV="venv one", PATH=os.defpath)
        env_two = dict(f.env, VIRTUAL_ENV="venv 'two'", PATH=str(f.root / "no-tmux"))
        supervised = start_session(f, "project 'two'", SESSIONS[1], restartable=True,
                                   binary=installed, env=env_two, flags=("keep-tool", "ignore-first-term"))
        sessions.append(supervised)
        newer = installed.with_suffix(".new")
        newer.symlink_to(f.binary)
        newer.replace(installed)
        f.binary = installed
        assert Path(f"/proc/{supervised[0].pid}/exe").stat().st_ino != installed.stat().st_ino
        registration, = f.data.glob(".restart-client-*/supervisor.json")
        record = json.loads(registration.read_text())
        registration.write_text(json.dumps(dict(record, protocol=999)))
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code != 0 and "unsupported running supervisor protocol" in text
        assert supervised[0].poll() is None, text
        registration.write_text(json.dumps(record))
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code != 0 and "Original sessions are still running" in text, text
        assert supervised[0].poll() is None and f.auth["alpha"] == json.loads(f.main_auth.read_text())
        assert not list(f.data.glob(".restart-client-*/attach.json"))
        assert not list(f.data.glob("resume-*.json")) and not list(Path("/tmp").glob("xswap-resume-*/socket"))
        sessions.insert(0, start_session(f, "project one", SESSIONS[0], env=env_one))
        def assert_tools():
            helpers = [int(pid) for pid in (supervised[2] / "tools").read_text().splitlines()]
            for pid in helpers:
                paths = Path(f"/proc/{pid}/fd")
                assert paths.is_dir(), "An independently running project tool was stopped"
                assert all(not os.readlink(fd).startswith(str(f.data / "locks") + "/")
                           for fd in paths.iterdir()), "A project tool inherited an account lease"
        assert_tools()
        switch_in_dashboard(f, SESSIONS, approve=False)
        # The caller may reissue the command after cancelling without having lost any sessions.
        before = [p.read_bytes() for p in [f.main_auth, f.registry]]
        args = ["switch", "beta", "--restart-sessions"]
        noninteractive = f.command(*args)
        assert noninteractive.returncode != 0 and "terminal" in noninteractive.stderr, noninteractive
        assert all(c.poll() is None for c, *_ in sessions)
        f.env["XSWAP_STOP_CODEX"] = "never"
        code, text = f.switch(args, b"[y/N]", b"y\n")
        assert code != 0 and "never" in text and all(child.poll() is None for child, *_ in sessions), text
        f.env["XSWAP_STOP_CODEX"] = "ask"
        # One unknown interactive client makes the whole restart unsafe.
        unmanaged, master, cwd, *_ = start_session(f, "background",
                "018e0000-0000-7000-9000-000000000001", flags=("keep-tool",))
        helper = int((cwd / "tools").read_text().strip())
        try:
            code, text = f.switch(args, b"[y/N]", b"y\n")
            assert code != 0 and "another process holds an account lease" in text, text
            assert unmanaged.poll() is None and all(c.poll() is None for c, *_ in sessions)
            assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
        finally:
            os.kill(helper, signal.SIGTERM)
            unmanaged.terminate()
            unmanaged.wait(timeout=5)
            os.close(master)
        blocked = []
        try:
            blocked.append(start_session(f, "untracked", "018e1899-3a66-7fca-bf21-07a6dd8d51fd", False))
            blocked.append(start_session(f, "app-server", "018e1899-3a66-7fca-bf21-07a6dd8d51ff",
                                         args=("app-server",)))
            code, text = f.switch(args, b"[y/N]", b"y\n")
            assert code != 0 and "cannot resume every running Codex" in text and "app-server" in text, text
            blocked_pids = [child.pid for child, *_ in blocked]
            assert all(f"PID {pid}" in text for pid in blocked_pids), text
            blocked_switch_in_dashboard(f, blocked_pids)
            assert all(child.poll() is None for child, *_ in sessions + blocked)
            assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
            blocked_switch_in_dashboard(f, blocked_pids, future_only=True)
            assert f.main_auth.read_bytes() == before[0]
            assert json.loads(f.registry.read_text()) == dict(json.loads(before[1]), default=2)
            probe = f.root / "report-home"
            probe.write_text('#!/bin/sh\nprintf "%s\\n" "$CODEX_HOME"\n')
            probe.chmod(0o700)
            home = Path(f.command("--codex-bin", probe, "run", check=True).stdout.strip())
            assert home != f.main and json.loads((home / "auth.json").read_text()) == f.auth["beta"]
            assert all(child.poll() is None for child, *_ in sessions + blocked)
            f.command("switch", "alpha", check=True)
            assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
        finally:
            for child, master, *_ in blocked:
                child.terminate()
                child.wait(timeout=5)
                os.close(master)
        # A new client that appeared while reviewing the exact process list never
        # receives a signal, and both initially selected clients stay alive.
        newcomers = []
        try:
            def add_client():
                newcomers.append(start_session(f, "newcomer", "018e1899-3a66-7fca-bf21-07a6dd8d51fe"))
            code, text = f.switch(args, b"[y/N]", b"y\n", on_prompt=add_client)
            assert code != 0 and "session list changed" in text and len(newcomers) == 1, text
            assert all(client.poll() is None for client, *_ in sessions + newcomers)
            assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
        finally:
            for client, master, *_ in newcomers:
                client.terminate()
                client.wait(timeout=5)
                os.close(master)
        f.env["PATH"] = str(f.root / "empty-path")
        try:
            code, text = f.switch(args, b"[y/N]", b"y\n")
            assert code != 0 and "tmux" in text, text
            assert all(client.poll() is None for client, *_ in sessions)
            assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
        finally:
            f.env["PATH"] = os.defpath
        code, text = f.switch(["switch", "beta"], b"[y/N]", b"n\n")
        assert code != 0 and all(child.poll() is None for child, *_ in sessions), text
        assert all(session in text for session in SESSIONS) and "cancelled" in text, text
        assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
        rc, config_prompt = f.switch(["config", "set", "default-account", "beta"], b"[y/N]", b"n\n")
        assert rc != 0 and all(uuid in config_prompt for uuid in SESSIONS), config_prompt
        f.env["VIRTUAL_ENV"] = "wrong switcher venv"
        text = switch_in_dashboard(f, SESSIONS, approve=True)
        assert_tools()
        assert (sessions[0][2] / "environment").read_text().splitlines() == ["venv one", os.defpath]
        assert (supervised[2] / "environment").read_text().splitlines() == ["venv 'two'", env_two["PATH"]]
        match = re.search(r"tmux -S (\S+) attach-session -t xswap-resume", text)
        assert match and Path(match[1]).is_socket(), text
        windows = subprocess.check_output(
            ["tmux", "-S", match[1], "list-windows", "-t", "xswap-resume", "-F", "#{window_name}"],
            env=f.env, text=True,
        ).splitlines()
        assert sorted(windows) == sorted(SESSIONS), windows
        receipt, = f.data.glob("resume-*.json")
        assert receipt.stat().st_mode & 0o077 == 0
        records = json.loads(receipt.read_text())
        assert sorted(entry["uuid"] for entry in records["sessions"]) == sorted(SESSIONS)
        assert records["targetSlot"] == 2 and records["mainHome"] == str(f.main)
        for session, (child, _, cwd, rollout, original) in zip(SESSIONS, sessions):
            eventually(lambda: (cwd / "resumed").exists(), f"Session {session} was not restarted: {text}")
            pid, home, owner, *argv = (cwd / "resumed").read_text().splitlines()
            old_pid = (cwd / "started").read_text().splitlines()[0]
            assert old_pid != pid and not Path(f"/proc/{old_pid}").exists()
            entry, = [r for r in records["sessions"] if r["uuid"] == session]
            assert entry["cwd"] == str(cwd) and entry["oldPid"] == int(old_pid)
            assert entry["terminal"].startswith("/dev/pts/")
            assert Path(f"/proc/{pid}").is_dir() and session in text
            assert Path(home) == f.main
            assert owner == "beta", "Codex did not observe the new account when it started"
            assert json.loads((Path(home) / "auth.json").read_text()) == f.auth["beta"]
            assert argv[-2:] == ["resume", session], argv
            assert rollout.read_text() == original
        # The second client was launched from a shell-style terminal under the
        # restartable supervisor. It must reconnect this very terminal/window.
        original_client = sessions[1][0]
        entry, = [r for r in records["sessions"] if r["uuid"] == SESSIONS[1]]
        expected = f"{original_client.pid} {entry['terminal']} {SESSIONS[1]}"
        def original_attached():
            clients = subprocess.check_output(
                ["tmux", "-S", match[1], "list-clients", "-F", "#{client_pid} #{client_tty} #{window_name}"],
                env=f.env, text=True,
            )
            return expected in clients.splitlines()
        eventually(original_attached, "The original terminal did not attach to its own restored conversation")
        def active_servers():
            return {socket: subprocess.check_output(
                ["tmux", "-S", socket, "display-message", "-p", "#{pid}"], env=f.env, text=True,
            ).strip() for socket in Path("/tmp").glob("xswap-resume-*/socket")}
        servers_before = active_servers()
        assert len(servers_before) == 1, servers_before
        previous = {(cwd / "resumed").read_text().splitlines()[0] for _, _, cwd, *_ in sessions}
        code, text = f.switch(["config", "unset", "default-account"], b"[y/N]", b"y\n")
        assert code == 0, text
        assert match[1] in text and active_servers() == servers_before, text
        assert original_attached()
        assert_tools()
        for session, (_, _, cwd, rollout, original) in zip(SESSIONS, sessions):
            pid, home, owner, *argv = (cwd / "resumed").read_text().splitlines()
            assert pid not in previous and Path(f"/proc/{pid}").is_dir()
            assert Path(home) == f.main and owner == "alpha" and argv[-2:] == ["resume", session]
            assert rollout.read_text() == original
        # Failure in one Codex after the account transaction must be reported
        # separately from a verified recovery in the other window.
        sessions[1][2].joinpath("fail-resume").touch()
        code, text = f.switch(args, b"[y/N]", b"y\n")
        assert code != 0 and "Global account switched to slot 2" in text, text
        assert "Verified resumed " + SESSIONS[0] in text and SESSIONS[1] in text
        assert "resumed writer not confirmed" in text and "Recovery list" in text, text
        assert json.loads(f.main_auth.read_text()) == f.auth["beta"]
        dead = subprocess.check_output(
            ["tmux", "-S", match[1], "list-panes", "-s", "-t", "xswap-resume",
             "-F", "#{window_name} #{pane_dead} #{pane_dead_status}"], text=True, env=f.env,
        ).splitlines()
        assert f"{SESSIONS[1]} 1 17" in dead, dead
        print("OK: mouse and config switches, lease isolation, timeout retry, native environment, supervisor upgrade, reattachment and partial failure")
    finally:
        for child, master, *_ in sessions:
            if child.poll() is None:
                child.terminate()
            child.wait(timeout=5)
            os.close(master)


def failed_attach(f):
    # Model an original terminal that cannot open a tmux client, while its
    # reserved pane, target account and resumed native writer are all healthy.
    real_tmux = shutil.which("tmux", path=f.env["PATH"])
    assert real_tmux
    shim = f.root / "tools"
    shim.mkdir()
    program = shim / "tmux"
    program.write_text('#!/bin/sh\nif [ "$3" = attach-session ]; then exit 23; fi\nexec "$REAL_TMUX" "$@"\n')
    program.chmod(0o700)
    f.env.update(PATH=str(shim) + ":" + f.env["PATH"], REAL_TMUX=real_tmux)
    old, master, cwd, *_ = start_session(f, "project", SESSIONS[0], restartable=True)
    try:
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code != 0 and "original terminal connection was not confirmed" in text, text
        assert "Verified resumed " + SESSIONS[0] in text and "attach manually" in text, text
        assert (cwd / "resumed").read_text().splitlines()[2] == "beta"
        assert old.wait(timeout=5) == 23
        print("OK: a failed original terminal reports the verified resume and manual attach")
    finally:
        if old.poll() is None:
            old.terminate()
            old.wait(timeout=5)
        os.close(master)


def upgraded_executable(f):
    old, master, cwd, rollout, original = start_session(f, "upgraded", SESSIONS[0])
    try:
        old_exe = Path(f"/proc/{old.pid}/exe")
        assert old_exe.samefile(f.fake)
        replacement = f.root / "new-codex"
        shutil.copy2(f.fake, replacement)
        replacement.replace(f.fake)
        assert old_exe.readlink() == Path(str(f.fake) + " (deleted)")
        assert old_exe.stat().st_nlink == 0 and not old_exe.samefile(f.fake)

        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code == 0 and "Verified resumed " + SESSIONS[0] in text, text
        pid, home, owner, *args = (cwd / "resumed").read_text().splitlines()
        assert old.poll() is not None and Path(f"/proc/{pid}/exe").samefile(f.fake)
        assert Path(home) == f.main and owner == "beta" and args[-2:] == ["resume", SESSIONS[0]]
        assert rollout.read_text() == original
        print("OK: a client running the replaced executable resumes its thread with the new executable")
    finally:
        if old.poll() is None:
            old.terminate()
            old.wait(timeout=5)
        os.close(master)


def worker(binary, outer_pidns, outer_mntns, scenario):
    # Only enter test code after checking the actual kernel isolation. The test never
    # runs xswap's switch command in the original machine's process namespace.
    if (os.getpid() != 1 or os.readlink("/proc/self/ns/pid") == outer_pidns
            or os.readlink("/proc/self/ns/mnt") == outer_mntns
            or os.readlink("/proc/self") != "1"):
        raise RuntimeError("A new PID namespace, mount namespace and private /proc are required")
    subprocess.run(["mount", "-t", "tmpfs", "-o", "mode=1777,size=128m", "tmpfs", "/tmp"],
                   cwd="/", check=True)
    with tempfile.TemporaryDirectory(prefix="xswap-restart-test-", dir="/tmp") as folder:
        fixture = Fixture(Path(folder), binary)
        source = SCRIPTS.parent / "tests/fixtures/restart_client.c"
        subprocess.run(["cc", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(fixture.fake)],
                       check=True, env=fixture.env)
        scenario(fixture)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=Path, default=SCRIPTS.parent / "target/release/xswap")
    parser.add_argument("--worker", nargs=2, help=argparse.SUPPRESS)
    scenarios = {"handoff": exercise, "attach-failure": failed_attach, "upgrade": upgraded_executable}
    parser.add_argument("--scenario", choices=scenarios, default="handoff", help=argparse.SUPPRESS)
    opts = parser.parse_args()
    if sys.platform != "linux":
        parser.error("Linux is required")
    binary = opts.binary.resolve(strict=True)
    if opts.worker:
        worker(binary, *opts.worker, scenarios[opts.scenario])
        return
    for program in ("unshare", "mount", "tmux", "cc"):
        if not shutil.which(program):
            parser.error(f"{program} is required")
    # Workers mount a private /tmp. With sudo, root in their user namespace can
    # also lose access to the original runner-owned checkout. Stage only the
    # suite's inputs under the UID that will be mapped into the namespace.
    with tempfile.TemporaryDirectory(prefix="xswap-restart-suite-", dir="/var/tmp") as folder:
        stage = Path(folder)
        scripts = stage / "scripts"
        scripts.mkdir()
        for name in ("test_restart_sessions.py", "test_picker.py", "demo_workflows.py"):
            shutil.copyfile(SCRIPTS / name, scripts / name)
        fixtures = stage / "tests/fixtures"
        fixtures.mkdir(parents=True)
        shutil.copyfile(SCRIPTS.parent / "tests/fixtures/restart_client.c", fixtures / "restart_client.c")
        executable = shutil.copy(binary, stage / "xswap")
        for case in scenarios:
            subprocess.run(["unshare", "--user", "--map-root-user", "--pid", "--fork", "--mount-proc",
                            sys.executable, scripts / "test_restart_sessions.py", executable,
                            "--worker", os.readlink("/proc/self/ns/pid"), os.readlink("/proc/self/ns/mnt"),
                            "--scenario", case], cwd=stage, check=True)


if __name__ == "__main__":
    main()
