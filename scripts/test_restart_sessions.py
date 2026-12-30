"""Linux end-to-end checks for a confirmed switch and resume, in a fresh PID namespace."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import sqlite3
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import threading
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


def resumed_report(cwd, previous=None):
    # Acquiring the writer lock precedes the fixture's atomic report rename.
    def read():
        try:
            rows = (cwd / "resumed").read_text().splitlines()
        except FileNotFoundError:
            return None
        return rows if rows[0] != previous else None
    return eventually(read, "Fixture did not publish a new resumed PID")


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
                  args=(), standalone=False, tmux_socket=None):
    cwd = fixture.root / name
    cwd.mkdir()
    for flag in flags:
        (cwd / flag).touch()
    relative = Path("sessions/2026/11/29", f"rollout-2026-11-29T09-00-00-{session}.jsonl")
    if "with-guardian" in flags:
        relative = relative.with_name(relative.stem + "_018e0000-0000-7000-9000-000000000002.jsonl")
    rollout = fixture.main / relative
    rollout.parent.mkdir(parents=True, exist_ok=True)
    (fixture.main / "thread-writer-locks").mkdir(exist_ok=True)
    payload = {"id": session, "cwd": str(cwd), "source": "cli", "originator": "codex_cli_rs"}
    original = json.dumps({"timestamp": "2026-11-29T09:00:00Z", "type": "session_meta",
                           "payload": payload}) + "\n"
    rollout.write_text(original)
    (cwd / "rollout.path").write_text(str(relative))
    (cwd / "session.id").write_text(session)
    if "with-guardian" in flags:
        other = SESSIONS[1]
        secondary = rollout.with_name(rollout.stem.split("_")[0].replace(session, other) + ".jsonl")
        guardian = dict(id=other, cwd=str(cwd), parent_thread_id=session,
                        session_id=session, source={"subagent": {"other": "guardian"}})
        secondary.write_text(json.dumps(dict(type="session_meta", payload=guardian)) + "\n")
        (cwd / "secondary.path").write_text(str(secondary))
        (cwd / "secondary.lock").write_text(str(fixture.main / "thread-writer-locks" / (other + ".lock")))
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
    if tmux_socket:
        command = ["tmux", "-S", tmux_socket, "-f", "/dev/null", "new-session", "-s", "original",
                   "--", *command]
    lease = None
    if standalone:
        # Model a terminal where no xswap supervisor is available, including
        # the inherited main-home lease of an earlier exec-style launcher.
        command = [fixture.fake, *args]
        locks = fixture.data / "locks"
        locks.mkdir(mode=0o700, exist_ok=True)
        token = hashlib.sha256(os.fsencode(fixture.main)).hexdigest()
        lease = (locks / (token + ".lock")).open("a+b")
        fcntl.flock(lease, fcntl.LOCK_SH)
    try:
        child = subprocess.Popen(command, env=env or fixture.env, cwd=cwd, stdin=slave, stdout=slave,
                                 stderr=slave, preexec_fn=own_terminal,
                                 pass_fds=() if lease is None else (lease.fileno(),))
    finally:
        if lease is not None:
            lease.close()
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


def ended_by_signal(f):
    """What ends the launcher reaches Codex, which may finish first, and no marker stays behind."""
    f.command("add", "--alias", "alpha", check=True)
    markers = lambda: list(f.data.glob(".restart-client-*"))
    cases = [("term", "save-first", lambda c, _: c.send_signal(signal.SIGTERM), 0),
             ("hangup", "save-first", lambda c, _: c.send_signal(signal.SIGHUP), 0),
             ("stuck", "never-ends", lambda c, _: c.send_signal(signal.SIGTERM), 128 + signal.SIGKILL),
             ("ctrl-c", "plain", lambda _, terminal: os.write(terminal, b"\x03"), 128 + signal.SIGINT)]
    for name, flag, end, code in cases:
        child, terminal, cwd, *_ = start_session(f, name, SESSIONS[0], flags=(flag,))
        try:
            assert len(markers()) == 1, (name, "is not supervised", markers())
            client = int((cwd / "started").read_text().splitlines()[0])
            assert client != child.pid
            end(child, terminal)
            assert child.wait(timeout=9) == code, (name, child.returncode)
            assert not Path(f"/proc/{client}").exists(), (name, "left its client running")
            assert (cwd / "saved").exists() == (flag == "save-first"), (name, "was cut off")
            assert not markers(), (name, "left", markers())
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            os.close(terminal)
    # Nothing can be passed on by a launcher that is killed itself: the next one clears up.
    killed, terminal, *_ = start_session(f, "killed", SESSIONS[0])
    live, other, *_ = start_session(f, "live", SESSIONS[1])
    killed.kill()
    killed.wait()
    os.close(terminal)
    assert len(markers()) == 2, markers()
    last, third, *_ = start_session(f, "last", SESSIONS[0], flags=("untracked",))
    left = {marker.name.split("-")[2] for marker in markers()}
    assert left == {str(live.pid), str(last.pid)}, left
    for child, terminal in ((live, other), (last, third)):
        child.terminate()
        child.wait(timeout=9)
        os.close(terminal)
    assert not markers(), markers()


def ended_during_switch(f):
    """An end that comes while a switch moves the session is an end, not a restart."""
    child, terminal, cwd, rollout, original = start_session(
        f, "leaving", SESSIONS[0], restartable=True, flags=("save-first",))
    ended = []
    def end():
        try:
            eventually(lambda: list(f.data.glob(".restart-client-*/attach.json")), "no handoff began")
            time.sleep(0.3)  # The switch has asked the client, which is still writing.
            child.send_signal(signal.SIGTERM)
            ended.append(child.wait(timeout=9))
        except Exception as error:  # Reported below: a thread's own failure would be lost.
            ended.append(error)
    ending = threading.Thread(target=end)
    try:
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n",
                              on_prompt=ending.start)
        ending.join()
        assert ended == [0], (ended, text)
        assert (cwd / "saved").exists() and not (cwd / "resumed").exists(), text
        assert code != 0 and SESSIONS[0] in text, text
        assert rollout.read_text() == original
        assert not list(f.data.glob(".restart-client-*"))
        print("OK: a launcher that is ended during a switch leaves, and the switch names the chat")
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        os.close(terminal)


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
        sessions.insert(0, start_session(f, "project one", SESSIONS[0], env=env_one, standalone=True))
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
                "018e0000-0000-7000-9000-000000000001", flags=("keep-tool",), standalone=True)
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
            blocked.append(start_session(f, "untracked", "018e1899-3a66-7fca-bf21-07a6dd8d51fd", False, standalone=True))
            blocked.append(start_session(f, "app-server", "018e1899-3a66-7fca-bf21-07a6dd8d51ff",
                                         args=("app-server",)))
            code, text = f.switch(args, b"[y/N]", b"y\n")
            assert code != 0 and "cannot resume every running Codex" in text and "app-server" in text, text
            blocked_pids = [child.pid for child, *_ in blocked]
            assert all(f"PID {pid}" in text for pid in blocked_pids), text
            # A plain switch retains the existing fallback. Declining must be harmless.
            code, prompt = f.switch(["switch", "beta"], b"[y/N]", b"n\n")
            assert code != 0 and "End these Codex processes and continue?" in prompt, prompt
            assert all(child.poll() is None for child, *_ in sessions + blocked)
            assert before == [p.read_bytes() for p in [f.main_auth, f.registry]]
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
                newcomers.append(start_session(f, "newcomer", "018e1899-3a66-7fca-bf21-07a6dd8d51fe", standalone=True))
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
        reports = {cwd: resumed_report(cwd) for _, _, cwd, *_ in sessions}
        assert_tools()
        assert (sessions[0][2] / "environment").read_text().splitlines() == ["venv one", os.defpath]
        assert (supervised[2] / "environment").read_text().splitlines() == ["venv 'two'", env_two["PATH"]]
        match = re.search(r"tmux -S (\S+) attach-session -t xswap-resume", text)
        assert match and Path(match[1]).is_socket(), text
        windows = subprocess.check_output(
            ["tmux", "-S", match[1], "list-windows", "-t", "xswap-resume", "-F", "#{window_name}"],
            env=f.env, text=True,
        ).splitlines()
        assert windows == [SESSIONS[0]], windows
        receipt, = f.data.glob("resume-*.json")
        assert receipt.stat().st_mode & 0o077 == 0
        records = json.loads(receipt.read_text())
        assert sorted(entry["uuid"] for entry in records["sessions"]) == sorted(SESSIONS)
        assert records["targetSlot"] == 2 and records["mainHome"] == str(f.main)
        for session, (child, _, cwd, rollout, original) in zip(SESSIONS, sessions):
            pid, home, owner, *argv = reports[cwd]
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
        original_client = sessions[1][0]
        entry, = [r for r in records["sessions"] if r["uuid"] == SESSIONS[1]]
        def original_attached():
            pid = reports[supervised[2]][0]
            return (os.getpgid(int(pid)) == original_client.pid
                    and Path(f"/proc/{pid}/fd/0").readlink() == Path(entry["terminal"])
                    and b"XSWAP_RESUMED_PANE" not in process_environment(pid))
        assert original_attached()
        def active_servers():
            return {socket: subprocess.check_output(
                ["tmux", "-S", socket, "display-message", "-p", "#{pid}"], env=f.env, text=True,
            ).strip() for socket in Path("/tmp").glob("xswap-resume-*/socket")}
        servers_before = active_servers()
        assert len(servers_before) == 1, servers_before
        code, text = f.switch(["config", "unset", "default-account"], b"[y/N]", b"y\n")
        assert code == 0, text
        assert match[1] in text and active_servers() == servers_before, text
        reports = {cwd: resumed_report(cwd, rows[0]) for cwd, rows in reports.items()}
        assert original_attached()
        assert_tools()
        for session, (_, _, cwd, rollout, original) in zip(SESSIONS, sessions):
            pid, home, owner, *argv = reports[cwd]
            assert Path(f"/proc/{pid}").is_dir()
            assert Path(home) == f.main and owner == "alpha" and argv[-2:] == ["resume", session]
            assert rollout.read_text() == original
        # Failure in one Codex after the account transaction must be reported
        # separately from a verified recovery in the other window.
        sessions[0][2].joinpath("fail-resume").touch()
        code, text = f.switch(args, b"[y/N]", b"y\n")
        assert code != 0 and "Global account switched to slot 2" in text, text
        assert "Verified resumed " + SESSIONS[1] in text and SESSIONS[0] in text, text
        assert "resumed writer not confirmed" in text and "Recovery list" in text, text
        assert json.loads(f.main_auth.read_text()) == f.auth["beta"]
        dead = subprocess.check_output(
            ["tmux", "-S", match[1], "list-panes", "-s", "-t", "xswap-resume",
             "-F", "#{window_name} #{pane_dead} #{pane_dead_status}"], text=True, env=f.env,
        ).splitlines()
        assert f"{SESSIONS[0]} 1 17" in dead, dead
        print("OK: mouse and config switches, lease isolation, timeout retry, native environment, supervisor upgrade, reattachment and partial failure")
    finally:
        for child, master, *_ in sessions:
            if child.poll() is None:
                child.terminate()
            child.wait(timeout=5)
            os.close(master)


def failed_attach(f):
    # A tmux-only launch must obtain a real foreground client before the
    # account transaction can commit. Simulate a client that exits instead.
    real_tmux = shutil.which("tmux", path=f.env["PATH"])
    assert real_tmux
    shim = f.root / "tools"
    shim.mkdir()
    program = shim / "tmux"
    program.write_text('#!/bin/sh\nif [ "$3" = attach-session ]; then exit 23; fi\n'
                       f'exec {shlex.quote(real_tmux)} "$@"\n')
    program.chmod(0o700)
    f.env.update(PATH=str(shim) + ":" + f.env["PATH"])
    old, master, cwd, *_ = start_session(f, "project", SESSIONS[0], restartable=True, binary=f.old_xswap)
    try:
        legacy_registration(f)
        before = f.main_auth.read_bytes()
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code != 0 and "original terminal did not attach" in text, text
        assert "Verified resumed" not in text and "manual attention" in text, text
        assert not (cwd / "resumed").exists() and f.main_auth.read_bytes() == before
        assert old.wait(timeout=5) == 23
        print("OK: failed legacy attachment prevents global commit and leaves a recovery receipt")
    finally:
        if old.poll() is None:
            old.terminate()
            old.wait(timeout=5)
        os.close(master)


def upgraded_executable(f):
    old, master, cwd, rollout, original = start_session(f, "upgraded", SESSIONS[0], standalone=True)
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
        pid, home, owner, *args = resumed_report(cwd)
        assert old.poll() is not None and Path(f"/proc/{pid}/exe").samefile(f.fake)
        assert Path(home) == f.main and owner == "beta" and args[-2:] == ["resume", SESSIONS[0]]
        assert rollout.read_text() == original
        print("OK: a client running the replaced executable resumes its thread with the new executable")
    finally:
        if old.poll() is None:
            old.terminate()
            old.wait(timeout=5)
        os.close(master)


def idle_handoff(f):
    # A supervised client can release its DB pool while retaining its writer.
    old, master, cwd, log, _ = start_session(f, "idle", SESSIONS[0], restartable=True,
                                             flags=("idle", "with-guardian"))
    database = f.main / "state_5.sqlite"
    before = f.main_auth.read_bytes()

    def refused():
        result = f.command("sessions", check=True).stdout
        assert "0 verified, 1 blocked" in result and "idle session" in result, result
        assert old.poll() is None and f.main_auth.read_bytes() == before

    try:
        refused()
        assert not database.exists(), "the reader created a DB"
        with sqlite3.connect(database) as db:
            db.execute("PRAGMA journal_mode=WAL")
            db.execute("CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, rollout_path TEXT, "
                       "source TEXT, archived INTEGER)")
            def update(**overrides):
                row = dict(id=SESSIONS[0], cwd=str(cwd), rollout_path=str(log), source="cli", archived=0)
                row.update(overrides)
                db.execute("DELETE FROM threads")
                db.execute("INSERT INTO threads VALUES (:id,:cwd,:rollout_path,:source,:archived)", row)
                db.commit()

            for changes in ({"id": SESSIONS[1]}, {"archived": 1}, {"source": "exec"},
                            {"cwd": str(f.root)}, {"rollout_path": str(cwd / "started")}):
                update(**changes)
                refused()
            update()
            extra = database.with_name("state_4.sqlite")
            extra.touch()
            refused()
            extra.unlink()
            assert "1 verified, 0 blocked" in f.command("sessions", check=True).stdout
            args = ["switch", "beta", "--restart-sessions"]
            # Changes between review and confirmation must invalidate the handoff.
            code, text = f.switch(args, b"[y/N]", b"y\n", lambda: update(archived=1))
            assert code != 0 and "idle session" in text, text
            refused()
            update()
            code, text = f.switch(args, b"[y/N]", b"y\n")
            assert code == 0 and "Verified resumed " + SESSIONS[0] in text, text
            assert resumed_report(cwd)[2] == "beta"
            assert db.execute("SELECT id FROM threads").fetchall() == [(SESSIONS[0],)]
        print("OK: idle writer matched the active shared index, unsafe and changed rows rejected")
    finally:
        os.close(master)


def guardian_handoff(f):
    old, master, cwd, _, _ = start_session(f, "guardian", SESSIONS[0], restartable=True,
                                           flags=("with-guardian",))
    try:
        path = Path((cwd / "secondary.path").read_text())
        header = json.loads(path.read_text())
        for change in ({"source": "cli", "session_id": SESSIONS[1], "parent_thread_id": None},
                       {"source": {"subagent": "review"}},
                       {"parent_thread_id": SESSIONS[1]},
                       {"session_id": SESSIONS[1]},
                       {"parent_thread_id": "018e0000-0000-7000-9000-000000000001",
                        "session_id": "018e0000-0000-7000-9000-000000000001"}):
            path.write_text(json.dumps(dict(header, payload=dict(header["payload"], **change))) + "\n")
            code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"n\n")
            assert code != 0 and "Restart preflight failed" in text and old.poll() is None, text
        path.write_text(json.dumps(header) + "\n")
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code == 0 and "Verified resumed " + SESSIONS[0] in text, text
        assert resumed_report(cwd)[2] == "beta"
        receipt, = f.data.glob("resume-*.json")
        assert [row["uuid"] for row in json.loads(receipt.read_text())["sessions"]] == [SESSIONS[0]]
        print("OK: only a verified guardian can accompany the resumed CLI thread")
    finally:
        os.close(master)


def selected_move(f):
    registry = json.loads(f.registry.read_text())
    registry["accounts"][1]["shareHistory"] = True
    f.registry.write_text(json.dumps(registry))
    old, master, cwd, *_ = start_session(f, "movable", SESSIONS[0], restartable=True)
    other, extra, *_ = start_session(f, "blocked", SESSIONS[1], tracked=False)
    before = [p.read_bytes() for p in (f.registry, f.main_auth)]
    try:
        pid = (cwd / "started").read_text().splitlines()[0]
        report = f.command("sessions", check=True).stdout
        assert "1 verified, 1 blocked" in report and f"PID {pid}" in report, report
        from test_picker import attached_terminal, Terminal, switch_snapshot
        argv = [f.binary, "tui", "--from-json", switch_snapshot(f)]
        with attached_terminal(argv, f.env, size=(30, 112)) as (child, tty, _, _):
            t = Terminal(tty)
            t.open_picker("Switch account...")
            t.click("beta@example.test", within_text=True)
            t.click("Move a session...")
            t.wait("1 eligible, 1 blocked")
            # A second click at the opener coordinates must not confirm restart.
            x, y = t.mouse_target("movable", within_text=True)
            click = f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode()
            t.send(click + click)
            t.wait_focused("Cancel")
            t.send(b"\r")
            t.wait("Switch account...")
            t.send(b"q")
            assert child.wait(timeout=5) == 0
        assert old.poll() is None and other.poll() is None
        args = ["sessions", "--to", "beta", "--pid", pid]
        rc, text = f.switch(args, b"[y/N]", b"n\n")
        assert rc and old.poll() is None and other.poll() is None, text
        rc, text = f.switch(args, b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + SESSIONS[0] in text, text
        assert other.poll() is None and [p.read_bytes() for p in (f.registry, f.main_auth)] == before
        resumed = resumed_report(cwd)
        assert resumed[2] == "beta" and Path(resumed[1]) != f.main
        assert json.loads(next(f.data.glob("resume-*.json")).read_text())["independent"]
        print("OK: moved only the selected session with another blocked, both defaults unchanged")
    finally:
        os.close(master)
        os.close(extra)


def legacy_registration(f, pid="*"):
    marker, = f.data.glob(f".restart-client-{pid}-*/supervisor.json")
    data = json.loads(marker.read_text())
    for key in ("in_place", "native_terminal", "program"):
        data.pop(key, None)
    marker.write_text(json.dumps(data))


def process_environment(pid):
    return {pair.split(b"=", 1)[0]: pair.split(b"=", 1)[1]
            for pair in Path(f"/proc/{pid}/environ").read_bytes().split(b"\0") if b"=" in pair}


def check_environment(before, pid):
    after = process_environment(pid)
    changed = sorted(k for k in before.keys() | after.keys()
                     if k not in (b"CODEX_HOME", b"CODEX_SQLITE_HOME") and before.get(k) != after.get(k))
    assert not changed, changed


def original_tmux(f, legacy=False):
    """The user may already be in an ordinary tmux pane. It must stay usable."""
    socket = f.root / "user.sock"
    client, master, cwd, *_ = start_session(f, "original tmux", SESSIONS[0], restartable=True,
                tmux_socket=socket, binary=f.old_xswap if legacy else None,
                env=dict(f.env, SHELL="/bin/bash", LANG="C.UTF-8", TMUX_USER_VAR="project-value"))
    def pane():
        return subprocess.check_output(["tmux", "-S", socket, "list-panes", "-F",
                    "#{pane_id} #{pane_pid} #{pane_tty} #{session_name}"], env=f.env, text=True)
    try:
        original = pane()
        initial = (cwd / "started").read_text().splitlines()[0]
        env = process_environment(initial)
        assert b"TMUX" in env and b"TMUX_PANE" in env
        if legacy and not f.old_xswap:
            legacy_registration(f)
        f.env.update(TMUX_USER_VAR="switch-value", TMUX="/tmp/switcher,42,0", TMUX_PANE="%42")
        pid = initial
        for slot in ["beta", "alpha"]:
            rc, text = f.switch(["switch", slot, "--restart-sessions"], b"[y/N]", b"y\n")
            assert rc == 0 and "tmux -S" not in text, text
            pid = resumed_report(cwd, pid)[0]
            check_environment(env, pid)
            assert pane() == original and client.poll() is None
            assert Path(f"/proc/{pid}/fd/0").readlink() == Path(original.split()[2])
        print(f"OK: preserved user's own tmux, pane ID, PTY and complete shell environment (legacy={legacy})")
    finally:
        os.close(master)


def detached_context(f):
    """Distinct standalone writers share a tmux server but no project environment."""
    origins = []
    secrets = []
    try:
        for i, session in enumerate(SESSIONS):
            proxy = f"http://test:fixture-proxy-{i}@127.0.0.1"
            settings = dict(HTTP_PROXY=proxy, CONDA_PREFIX=f"/venv/{i}", CONDA_PREFIX_1=f"/base/{i}",
                            LD_LIBRARY_PATH=f"/lib-{i}", LANG="C.UTF-8", XDG_CONFIG_HOME=f"/config-{i}",
                            SSH_AUTH_SOCK=f"/tmp/private-{i}", CUDA_VISIBLE_DEVICES=str(i), SHELL="/bin/bash",
                            PYTHONPATH=os.fsdecode(b"raw-\xff-" + str(i).encode()), TMPDIR=str(f.root))
            env = dict(f.env, **settings, OPENAI_API_KEY="old-key", CODEX_ACCESS_TOKEN="old-token",
                       PRIVATE_TOKEN="fixture-do-not-copy", CODEX_THREAD_ID="old-id")
            _, master, cwd, *_ = start_session(f, f"standalone {i}", session, standalone=True, env=env)
            origins.append((master, cwd, settings))
            secrets.append(proxy.encode())
        f.env.update(HERDR_PANE_ID="foreign", HERDR_ENV="1", HERDR_SOCKET_PATH="/tmp/wrong",
                     SWITCH_ONLY="must stay absent", LD_LIBRARY_PATH="/switch", HTTP_PROXY="wrong",
                     CONDA_PREFIX_2="/other", SSH_AUTH_SOCK="/tmp/other", CUDA_VISIBLE_DEVICES="wrong",
                     OPENAI_API_KEY="switch-key", CODEX_ACCESS_TOKEN="wrong")
        previous = {}
        for name in ("beta", "alpha"):
            rc, text = f.switch(["switch", name, "--restart-sessions"], b"[y/N]", b"y\n")
            assert rc == 0 and "tmux -S" in text and "Launch environment changed" not in text, text
            for _, cwd, original in origins:
                pid, _, owner, *_ = resumed_report(cwd, previous.get(cwd))
                previous[cwd] = pid
                env = process_environment(pid)
                assert owner == name
                for key, value in original.items():
                    assert env.get(key.encode()) == os.fsencode(value), key
                assert b"TMUX" in env and b"XSWAP_RESUMED_PANE" in env
                assert not (set(env) & {b"SWITCH_ONLY", b"HERDR_PANE_ID", b"HERDR_SOCKET_PATH",
                           b"OPENAI_API_KEY", b"CODEX_ACCESS_TOKEN", b"PRIVATE_TOKEN", b"CONDA_PREFIX_2",
                           b"CODEX_THREAD_ID"})
                assert all(secret not in Path(f"/proc/{pid}/cmdline").read_bytes() for secret in secrets)
            socket = re.search(r"tmux -S (\S+)", text)[1]
            server = subprocess.check_output(["tmux", "-S", socket, "display-message", "-p", "#{pid}"],
                                             env=f.env, text=True).strip()
            assert not (process_environment(server).keys() & {b"HTTP_PROXY", b"SWITCH_ONLY", b"OPENAI_API_KEY"})
            for file in [*Path(socket).parent.glob("*"), *f.data.glob("resume-*.json")]:
                if file.is_file():
                    assert not any(secret in file.read_bytes() for secret in secrets)
        print("OK: isolated fallback windows, empty switcher environment, no project values in tmux or receipts")
    finally:
        for master, *_ in origins:
            os.close(master)


def replaced_program(f, legacy=False):
    # A wrapper's own location, including changes during confirmation, matters.
    wrapper = f.root / "client-wrapper"
    def install():
        replacement = wrapper.with_suffix(".tmp")
        replacement.write_text(f'#!/bin/sh\nexport PROJECT_WRAPPER=original\nexport TERM="$TERM-wrapper"\nexec {shlex.quote(str(f.fake))} "$@"\n')
        replacement.chmod(0o700)
        replacement.replace(wrapper)
    install()
    old, master, cwd, *_ = start_session(f, "wrapped", SESSIONS[0], restartable=legacy,
            env=dict(f.env, XSWAP_CODEX_BIN=str(wrapper)), binary=f.old_xswap if legacy else None)
    if legacy:
        legacy_registration(f)
    try:
        args = ["switch", "beta", "--restart-sessions"]
        before = [x.read_bytes() for x in (f.registry, f.main_auth)]
        initial = (cwd / "started").read_text().splitlines()[0]
        env = process_environment(initial)
        def edit_in_place():
            with wrapper.open("a") as file:
                file.write("# modified\n")
        rc, text = f.switch(args, b"[y/N]", b"y\n", on_prompt=edit_in_place)
        assert rc and "installation changed" in text and old.poll() is None, text
        rc, text = f.switch(args, b"[y/N]", b"y\n", on_prompt=install)
        assert rc and "installation changed" in text, text
        assert old.poll() is None and not (cwd / "resumed").exists()
        rc, text = f.switch(args, b"[y/N]", b"y\n", on_prompt=wrapper.unlink)
        assert rc and "original Codex executable is unavailable" in text, text
        assert old.poll() is None and not (cwd / "resumed").exists()
        assert before == [x.read_bytes() for x in (f.registry, f.main_auth)]
        install()
        rc, text = f.switch(args, b"[y/N]", b"y\n")
        assert rc == 0 and "original terminal" in text and "tmux -S" not in text, text
        pid = resumed_report(cwd)[0]
        assert process_environment(pid)[b"PROJECT_WRAPPER"] == b"original"
        check_environment(env, pid)
        assert os.getpgid(int(pid)) == old.pid
        assert "Launch environment changed" not in text, text
        # External wrapper behaviour may legitimately change even when its
        # file is stable throughout confirmation. Detect drift after startup
        # without retrying, printing private values or creating a second writer.
        wrapper.write_text(f'#!/bin/sh\nexport PROJECT_WRAPPER=sensitive-changed-value\nexec {shlex.quote(str(f.fake))} "$@"\n')
        rc, text = f.switch(["sessions", "--to", "alpha", "--pid", pid], b"[y/N]", b"y\n")
        assert rc == 0 and "Launch environment changed" in text and "sensitive-changed-value" not in text, text
        assert "1 verified, 0 blocked" in f.command("sessions", check=True).stdout
        print("OK: original wrapper preserved, confirmation races blocked, post-launch environment drift reported")
    finally:
        os.close(master)


def project_context(f, herdr=False, legacy=False):
    """Two independent installations. Neither is the binary used in the switch shell."""
    rows = []
    issues = []
    try:
        for i, session in enumerate(SESSIONS):
            bindir = f.root / f"project-{i}-bin"
            bindir.mkdir()
            program = bindir / f.fake.name
            shutil.copyfile(f.fake, program)
            program.chmod(0o755)
            env = dict(f.env, XSWAP_CODEX_BIN=str(program), PATH=str(bindir) + ":" + os.defpath,
                       PROJECT_WORKSPACE=f"env-{i}", VIRTUAL_ENV=f"/venv/{i}",
                       CONDA_PREFIX=f"/opt/env-{i}", CONDA_PREFIX_1=f"/opt/base-{i}", CONDA_SHLVL="2",
                       LD_LIBRARY_PATH=f"/opt/lib {i}", CUDA_VISIBLE_DEVICES=str(i),
                       PYTHONPATH=f"/tmp/testing-{i}", SSH_AUTH_SOCK=f"/tmp/test-agent-{i}",
                       HTTP_PROXY=f"http://127.0.0.1:80{i}", LANG="C.UTF-8", SHELL="/bin/bash",
                       XDG_CONFIG_HOME=f"/project-{i}/config", TMPDIR=str(f.root), TEST_EMPTY="",
                       PROJECT_QUOTED="a=b ' #$(false)\n; ", TEST_BYTES=os.fsdecode(b"x\xffy"),
                       OPENAI_API_KEY="fixture-must-not-reach-codex")
            if i:
                env.update(TMUX="/tmp/user-tmux,77,0", TMUX_PANE="%44", TERM="tmux-256color")
            if herdr:
                env.update(HERDR_ENV="1", HERDR_PANE_ID=f"w1:p{i}", HERDR_SOCKET_PATH="/tmp/fixture-socket")
            old, master, cwd, *_ = start_session(f, f"source {i}", session, restartable=True,
                    env=env, binary=f.old_xswap if legacy else None)
            if legacy and not f.old_xswap:
                legacy_registration(f, old.pid)
            pid = (cwd / "started").read_text().splitlines()[0]
            tty = Path(f"/proc/{pid}/fd/0").readlink()
            rows.append((old, master, cwd, program, pid, tty, process_environment(pid)))
        f.env.update(SWITCH_ONLY="must stay absent", PROJECT_WORKSPACE="switch shell", LANG="C",
                     CONDA_PREFIX_1="switcher", LD_LIBRARY_PATH="/switch", SSH_AUTH_SOCK="/tmp/switch",
                     HTTP_PROXY="http://127.0.0.1:65530", OPENAI_API_KEY="wrong", CUDA_VISIBLE_DEVICES="5")
        rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert rc == 0 and "Launch environment changed" not in text, text
        def check(row, slot, previous=None):
            old, _, cwd, program, original, tty, env = row
            pid, _, owner, *_ = resumed_report(cwd, previous)
            assert owner == slot and pid != original
            if not Path(f"/proc/{pid}/exe").samefile(program):
                issues.append("used switching shell's binary")
            if Path(f"/proc/{pid}/fd/0").readlink() != tty or os.getpgid(int(pid)) != old.pid:
                issues.append("left original foreground terminal")
            actual = process_environment(pid)
            delta = sorted(str(k) for k in set(env) | set(actual)
                           if k not in (b"CODEX_HOME", b"CODEX_SQLITE_HOME") and env.get(k) != actual.get(k))
            if delta:
                issues.append(f"environment changed: {delta}")
            assert b"OPENAI_API_KEY" not in actual and old.poll() is None
            return pid
        pids = [check(r, "beta") for r in rows]
        assert not issues, issues
        before = [p.read_bytes() for p in (f.registry, f.main_auth)]
        rc, text = f.switch(["sessions", "--to", "alpha", "--pid", pids[0]], b"[y/N]", b"y\n")
        assert rc == 0, text
        second = check(rows[0], "alpha", pids[0])
        assert check(rows[1], "beta") == pids[1] and second != pids[0]
        (rows[0][2] / "fail-once").touch()
        rc, text = f.switch(["sessions", "--to", "beta", "--pid", second], b"[y/N]", b"y\n")
        assert rc and "Restored " + SESSIONS[0] in text, text
        assert check(rows[0], "alpha", second) != second and not issues, issues
        assert before == [p.read_bytes() for p in (f.registry, f.main_auth)]
        print(f"OK: per-project environment, executable, PTY, repeated move and rollback (Herdr={herdr}, old={legacy})")
    finally:
        for _, master, *_ in rows:
            os.close(master)


def herdr_handoff(f, legacy=False):
    context = dict(HERDR_ENV="1", HERDR_WORKSPACE_ID="w23", HERDR_TAB_ID="w23:t3",
                   HERDR_PANE_ID="w23:p4", HERDR_SOCKET_PATH="/tmp/fixture socket",
                   HERDR_BIN_PATH="/tmp/herdr")
    env = dict(f.env, **context, VIRTUAL_ENV="source venv")
    old, master, cwd, rollout, original = start_session(
        f, "project ' #() ;", SESSIONS[0], restartable=True, env=env,
        binary=f.old_xswap if legacy else None)
    marker, = f.data.glob(".restart-client-*/supervisor.json")
    if legacy:
        # The v1 registration and attach ticket are shared with earlier binaries.
        legacy_registration(f)
    f.env.update(HERDR_ENV="1", HERDR_PANE_ID="other", HERDR_SOCKET_PATH="/tmp/foreign")
    if not legacy:
        f.env["PATH"] = str(f.root / "no-tmux")
    initial = (cwd / "started").read_text().splitlines()[0]
    tty = Path(f"/proc/{initial}/fd/0").readlink()

    def verify(owner, previous):
        assert old.poll() is None, os.read(master, 4096)
        pid, home, actual, *args = resumed_report(cwd, previous)
        assert actual == owner and args[-2:] == ["resume", SESSIONS[0]], (pid, home, actual, args)
        assert Path(f"/proc/{pid}/fd/0").readlink() == tty
        assert os.getpgid(int(pid)) == old.pid
        assert Path(f"/proc/{old.pid}/task/{old.pid}/children").read_text().split() == [pid]
        raw = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        for key, val in context.items():
            assert f"{key}={val}".encode() in raw, key
        assert b"VIRTUAL_ENV=source venv" in raw
        assert not any(item.startswith((b"TMUX=", b"TMUX_PANE=", b"XSWAP_RESUMED_PANE=")) for item in raw)
        assert not list(Path("/tmp").glob("xswap-*/socket"))
        assert rollout.read_text() == original
        assert json.loads(marker.read_text())["in_place"]
        return pid

    try:
        args = ["switch", "beta", "--restart-sessions"]
        rc, text = f.switch(args, b"[y/N]", b"n\n")
        assert rc and old.poll() is None and not (cwd / "resumed").exists(), text
        rc, text = f.switch(args, b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + SESSIONS[0] in text and "tmux -S" not in text, text
        assert "Herdr tracking was not confirmed" in text, text  # no server on the test socket
        pid = verify("beta", initial)
        assert pid != initial
        f.env["PATH"] = str(f.root / "no-tmux")
        before = [p.read_bytes() for p in (f.registry, f.main_auth)]
        rc, text = f.switch(["sessions", "--to", "alpha", "--pid", pid], b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + SESSIONS[0] in text, text
        second = verify("alpha", pid)
        assert second != pid and before == [p.read_bytes() for p in (f.registry, f.main_auth)]
        (cwd / "fail-once").touch()
        rc, text = f.switch(["sessions", "--to", "beta", "--pid", second], b"[y/N]", b"y\n")
        assert rc and "Restored " + SESSIONS[0] in text, text
        last = verify("alpha", second)
        os.kill(int(last), signal.SIGTERM)
        assert old.wait(timeout=4) == 128 + signal.SIGTERM
        assert not marker.exists()
        print("OK: Herdr original PTY, pane, foreground group, no nested tmux, retry and rollback",
              "(legacy upgrade)" if legacy else "(no tmux installed)")
    finally:
        os.close(master)


def nested_herdr(f):
    if not f.old_xswap:
        print("SKIP: --old-xswap needed to prepare a preexisting private tmux client")
        return
    context = dict(f.env, HERDR_ENV="1", HERDR_PANE_ID="w23:p4", HERDR_SOCKET_PATH="/tmp/fixture")
    client, master, cwd, _, _ = start_session(f, "nested", SESSIONS[0], restartable=True,
                                            env=context, binary=f.old_xswap)
    try:
        pid = (cwd / "started").read_text().splitlines()[0]
        tty = Path(f"/proc/{pid}/fd/0").readlink()
        new = f.binary
        f.binary = f.old_xswap
        f.env.update(HERDR_ENV="1", HERDR_PANE_ID="wrong", HERDR_SOCKET_PATH="/tmp/wrong")
        rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert rc == 0 and "tmux -S" in text, text
        f.binary = new
        inner = resumed_report(cwd)[0]
        assert Path(f"/proc/{inner}/fd/0").readlink() != tty
        # The old writer inherited the switching shell's Herdr environment.
        # Only the attached original tmux client knows the correct pane.
        assert b"HERDR_PANE_ID=wrong" in Path(f"/proc/{inner}/environ").read_bytes().split(b"\0")
        socket = re.search(r"tmux -S (\S+)", text)[1]
        view, slave = pty.openpty()
        viewer = subprocess.Popen(["tmux", "-S", socket, "attach-session", "-t", "xswap-resume"],
                                  cwd=cwd, env=f.env, preexec_fn=own_terminal,
                                  stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        try:
            eventually(lambda: "multiple viewers" in f.command("sessions", check=True).stdout,
                       "second viewer did not prevent taking over the old tmux client")
            rc, text = f.switch(["sessions", "--to", "alpha", "--pid", inner], b"[y/N]", b"y\n")
            assert rc and "multiple viewers" in text and Path(f"/proc/{inner}").exists(), text
        finally:
            os.close(view)
            viewer.wait(timeout=4)
        eventually(lambda: "tmux to original Herdr pane" in f.command("sessions", check=True).stdout,
                   "eligible client did not reappear after extra viewer detached")
        rc, text = f.switch(["sessions", "--to", "alpha", "--pid", inner], b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + SESSIONS[0] in text, text
        moved = resumed_report(cwd, inner)[0]
        assert Path(f"/proc/{moved}/fd/0").readlink() == tty, text
        assert os.getpgid(int(moved)) == client.pid
        env = Path(f"/proc/{moved}/environ").read_bytes().split(b"\0")
        assert b"HERDR_PANE_ID=w23:p4" in env and b"HERDR_PANE_ID=wrong" not in env
        assert not any(e.startswith(b"TMUX=") for e in env)
        print("OK: original Herdr client restored from a preexisting xswap tmux window")
    finally:
        os.close(master)


def mixed_terminals(f):
    old, master, cwd, *_ = start_session(f, "herdr", SESSIONS[0], restartable=True,
        env=dict(f.env, HERDR_ENV="1", HERDR_PANE_ID="w2:p1"))
    other, extra, project, *_ = start_session(f, "regular", SESSIONS[1], standalone=True)
    f.env.update(HERDR_ENV="1", HERDR_PANE_ID="wrong", HERDR_SOCKET_PATH="/tmp/wrong")
    try:
        rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert rc == 0 and "tmux -S" in text and "Herdr" in text, text
        assert old.poll() is None and other.poll() is not None
        for folder, native in [(cwd, True), (project, False)]:
            pid = resumed_report(folder)[0]
            env = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
            assert (b"HERDR_PANE_ID=w2:p1" in env) == native
            assert (b"XSWAP_RESUMED_PANE=1" in env) != native
            assert b"HERDR_PANE_ID=wrong" not in env and b"HERDR_SOCKET_PATH=/tmp/wrong" not in env
        receipt = json.loads(next(f.data.glob("resume-*.json")).read_text())
        assert [r["progress"] for r in receipt["sessions"]] == ["writerVerified", "writerVerified"]
        print("OK: mixed Herdr and tmux batch preserves the right terminal for each conversation")
    finally:
        os.close(master)
        os.close(extra)


def rollback_stopped(f):
    first, master, cwd, *_ = start_session(f, "recover", SESSIONS[0], restartable=True)
    second, extra, *_ = start_session(f, "busy", SESSIONS[1], flags=("ignore-first-term",), standalone=True)
    try:
        rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert rc and "Restored " + SESSIONS[0] in text, text
        assert second.poll() is None and resumed_report(cwd)[2] == "alpha"
        receipt = json.loads(next(f.data.glob("resume-*.json")).read_text())
        assert [s["progress"] for s in receipt["sessions"]] == ["originalRestored", "originalRunning"]
        assert json.loads(f.main_auth.read_text()) == f.auth["alpha"]
        print("OK: partial stop restores the exited writer under its original account")
    finally:
        os.close(master)
        os.close(extra)


def failed_target_launch(f):
    old, master, cwd, *_ = start_session(f, "fallback", SESSIONS[0], restartable=True)
    try:
        (cwd / "fail-once").touch()
        code, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert code != 0 and "Restored " + SESSIONS[0] in text, text
        assert json.loads(f.main_auth.read_text()) == f.auth["beta"]
        resumed = resumed_report(cwd)
        assert resumed[2] == "alpha" and Path(resumed[1]) != f.main
        receipt = json.loads(next(f.data.glob("resume-*.json")).read_text())
        assert receipt["globalCommitted"] and receipt["sessions"][0]["progress"] == "originalRestored"
        assert old.poll() is None
        print("OK: failed target startup restores the original account independently after commit")
    finally:
        os.close(master)


def detached_clean_exit(f):
    """A clean exit before the writer opens must still allow a recovery launch."""
    registry = json.loads(f.registry.read_text())
    registry["accounts"][1]["shareHistory"] = True
    f.registry.write_text(json.dumps(registry))
    child, master, cwd, *_ = start_session(f, "clean-exit", SESSIONS[0], standalone=True,
                                           flags=("allow-clean-exit", "delay-report"))
    try:
        before = [p.read_bytes() for p in (f.registry, f.main_auth)]
        pid = str(child.pid)
        for _ in range(2):
            (cwd / "exit-once").touch()
            code, text = f.switch(["sessions", "--to", "beta", "--pid", pid], b"[y/N]", b"y\n")
            assert code and "Restored " + SESSIONS[0] in text, text
            pid, _, owner, *_ = resumed_report(cwd, pid)
            assert owner == "alpha" and child.poll() is not None
            assert before == [p.read_bytes() for p in (f.registry, f.main_auth)]
        socket = re.search(r"tmux -S (\S+)", text)[1]
        os.kill(int(pid), signal.SIGUSR1)
        eventually(lambda: subprocess.run(["tmux", "-S", socket, "has-session"], env=f.env,
                                         capture_output=True).returncode, "Verified pane did not close")
        print("OK: fresh and reused tmux panes survive early clean exits until a writer is verified")
    finally:
        os.close(master)


def login_rotation(f):
    home = Path(json.loads(f.registry.read_text())["accounts"][0]["home"])
    for file, day in [(f.main_auth, "01"), (home / "auth.json", "02")]:
        auth = json.loads(file.read_text())
        auth["last_refresh"] = "2026-12-" + day + "T00:00:00Z"
        auth["tokens"]["refresh_token"] = "fake-" + day
        file.write_text(json.dumps(auth))
    latest = json.loads((home / "auth.json").read_text())
    assert Path(json.loads(f.command("resolve", "alpha", "--json", check=True).stdout)["codexHome"]) == home
    f.command("switch", "beta", check=True)
    assert json.loads((home / "auth.json").read_text()) == latest
    f.command("switch", "alpha", check=True)
    assert json.loads(f.main_auth.read_text()) == latest
    print("OK: newer saved credentials survive switching away and back")


def native_project(f, codex):
    """Use the installed CLI against a synthetic rollout without a network or real account."""
    f.env["XSWAP_CODEX_BIN"] = str(codex)
    cwd = f.root / "project"
    cwd.mkdir()
    (f.main / "config.toml").write_text(
        'model_provider="localfixture"\ncheck_for_update_on_startup=false\n'
        '[model_providers.localfixture]\nname="Fixture"\n'
        'base_url="http://127.0.0.1:9/v1"\nwire_api="responses"\n'
        f'[projects."{cwd}"]\ntrust_level="trusted"\n'
    )
    session = SESSIONS[0]
    stamp = "2026-11-29T09:00:00.000Z"
    log = f.main / "sessions/2026/11/29" / f"rollout-2026-11-29T09-00-00-{session}.jsonl"
    log.parent.mkdir(parents=True)
    message = "Synthetic offline test message."
    rows = [
        dict(type="session_meta", payload=dict(id=session, session_id=session, timestamp=stamp,
             cwd=str(cwd), originator="codex_cli_rs", cli_version="0.177.4",
             source="cli", model_provider="localfixture")),
        dict(type="response_item", payload=dict(type="message", role="user",
             content=[dict(type="input_text", text=message)])),
        dict(type="event_msg", payload=dict(type="user_message", message=message, images=[],
             local_images=[], text_elements=[])),
    ]
    original = "".join(json.dumps(dict(timestamp=stamp, **r)) + "\n" for r in rows).encode()
    log.write_bytes(original)
    return cwd, session, log, original


def native_handoff(f, codex):
    cwd, session, log, original = native_project(f, codex)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
    source = dict(f.env, VIRTUAL_ENV="/my/venv", CONDA_PREFIX="/my/project", PROJECT_CONTEXT="native",
                  LANG="C.UTF-8", CUDA_VISIBLE_DEVICES="2", XDG_CACHE_HOME=str(f.root / "cache"))
    old = subprocess.Popen([f.binary, "run", "alpha", "--restartable", "--", "resume", session],
                           cwd=cwd, env=source, stdin=slave, stdout=slave, stderr=slave,
                           preexec_fn=own_terminal)
    f.old_clients.append(old)
    os.close(slave)
    try:
        deadline = time.monotonic() + 15
        check_at = time.monotonic() + 1
        report = ""
        while time.monotonic() < deadline and old.poll() is None:
            if select.select([master], [], [], 0.1)[0]:
                data = os.read(master, 65536)
                if b"\x1b[6n" in data:
                    os.write(master, b"\x1b[1;1R")
                if b"\x1b[c" in data:
                    os.write(master, b"\x1b[?1;2c")
            if time.monotonic() >= check_at:
                check_at += 1
                report = f.command("sessions", check=True).stdout
                if session in report:
                    break
        assert session in report, report
        initial = re.search(r"^PID (\d+)", report, re.M).group(1)
        initial_env = process_environment(initial)
        tty = Path(f"/proc/{initial}/fd/0").readlink()
        def verify_context(pid):
            check_environment(initial_env, pid)
            assert Path(f"/proc/{pid}/fd/0").readlink() == tty
            assert os.getpgid(int(pid)) == old.pid
        f.env.update(VIRTUAL_ENV="wrong", CONDA_PREFIX="wrong", PROJECT_CONTEXT="wrong",
                     CUDA_VISIBLE_DEVICES="9", SWITCHER_ONLY="true")
        rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + session in text, text
        assert json.loads(f.main_auth.read_text()) == f.auth["beta"]
        report = f.command("sessions", check=True).stdout
        assert "slot 2" in report and session in report, report
        pid = re.search(r"^PID (\d+)", report, re.M).group(1)
        verify_context(pid)
        before = [p.read_bytes() for p in (f.main_auth, f.registry)]
        args = ["sessions", "--to", "alpha", "--pid", pid]
        rc, text = f.switch(args, b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + session in text, text
        assert [p.read_bytes() for p in (f.main_auth, f.registry)] == before
        report = f.command("sessions", check=True).stdout
        assert "slot 1" in report and session in report, report
        verify_context(re.search(r"^PID (\d+)", report, re.M).group(1))
        assert log.read_bytes().startswith(original) and old.poll() is None
        print("OK: offline native Codex resumed after a full switch and an independent move")
    finally:
        os.close(master)


def native_herdr(f, codex, herdr, nested):
    """A disposable named server under a private HOME, /proc, /tmp and network."""
    cwd, session, log, original = native_project(f, codex)
    # Keep the socket path below the Unix path length limit.
    config = f.home / ".config/herdr"
    config.mkdir(parents=True)
    (config / "config.toml").write_text("onboarding=false\n[update]\nversion_check=false\nmanifest_check=false\n")
    env = dict(f.env, SHELL="/bin/bash", XDG_CONFIG_HOME=str(config.parent),
               VIRTUAL_ENV="/my/venv", CONDA_PREFIX="/my/project", PROJECT_CONTEXT="native",
               LANG="C.UTF-8", CUDA_VISIBLE_DEVICES="2")
    if not f.old_xswap:
        # Match a plain codex -> xswap invocation in a user's shell.
        env.pop("CODEX_HOME")
        launcher = f.root / "codex"
        launcher.symlink_to(f.binary)
        registry = json.loads(f.registry.read_text())
        registry["accounts"][0]["shareHistory"] = True
        f.registry.write_text(json.dumps(registry))
    name = "qa-" + f.root.name[-6:]
    base = [herdr, "--session", name]
    def control(*args, check=True):
        reply = subprocess.run([*base, *args], cwd=cwd, env=env, capture_output=True,
                               check=False, text=True, timeout=6)
        if reply.returncode:
            if check:
                raise AssertionError(f"Herdr {args[0]} {args[1]} failed with exit code {reply.returncode}")
            return None
        if args[0:2] in (("pane", "run"), ("pane", "read")):
            return reply.stdout or reply.stderr
        return json.loads(reply.stdout)["result"]

    # Keep this test independent of the user's installed plugins and hooks.
    # With no SessionStart hook the only source of the new ID is xswap.
    server = subprocess.Popen([*base, "server"], cwd=cwd, env=env, stdin=subprocess.DEVNULL)
    try:
        eventually(lambda: control("pane", "list", check=False), "Herdr server did not start")
        panes = control("pane", "list")["panes"]
        if not panes:
            control("workspace", "create", "--cwd", str(cwd), "--no-focus")
            panes = control("pane", "list")["panes"]
        pane, = panes
        pane_id = pane["pane_id"]
        command = [str(f.old_xswap), "run", "alpha", "--restartable", "--"] if f.old_xswap else [str(launcher)]
        command += ["resume", session]
        control("pane", "run", pane_id, shlex.join(command))
        def writer(slot, require_session=True):
            listing = f.command("sessions", check=True).stdout
            m = re.search(rf'^PID (\d+)  "([^"]+)"  slot {slot}  {session}', listing, re.M)
            if not m:
                return
            info = control("agent", "get", pane_id, check=False)
            if not info:
                return
            agent = info["agent"]
            if agent["agent"] != "codex" or agent["agent_status"] not in ("idle", "done", "working"):
                return
            assert agent["pane_id"] == pane_id
            if require_session:
                tracked = agent.get("agent_session") or {}
                if tracked.get("value") != session:
                    return
                assert tracked["source"] == "herdr:codex"
            info = control("pane", "process-info", "--pane", pane_id)["process_info"]
            assert int(m[1]) in [p["pid"] for p in info["foreground_processes"]]
            raw = Path(f"/proc/{m[1]}/environ").read_bytes().split(b"\0")
            assert f"HERDR_PANE_ID={pane_id}".encode() in raw
            assert not any(e.startswith((b"TMUX=", b"XSWAP_RESUMED_PANE=")) for e in raw)
            return m[1], m[2]
        pid, tty = eventually(lambda: writer(1, False), "initial Codex tracking", timeout=20)
        initial_env = process_environment(pid)
        f.env.update(HERDR_ENV="1", HERDR_PANE_ID="foreign", HERDR_SOCKET_PATH="/tmp/wrong",
                     VIRTUAL_ENV="wrong", CONDA_PREFIX="wrong", PROJECT_CONTEXT="wrong",
                     CUDA_VISIBLE_DEVICES="9", SWITCHER_ONLY="true")
        if nested:
            # Reproduce the already-migrated case with an actual previous build.
            new = f.binary
            f.binary = f.old_xswap
            rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
            f.binary = new
            assert rc == 0 and "tmux -S" in text, text
            listing = f.command("sessions", check=True).stdout
            inner = re.search(rf'^PID (\d+)  "([^"]+)"  slot 2  {session}', listing, re.M)
            assert inner and inner[2] != tty, listing
            rc, text = f.switch(["sessions", "--to", "alpha", "--pid", inner[1]], b"[y/N]", b"y\n")
            assert rc == 0 and "Herdr tracking was not confirmed" not in text and "Launch environment changed" not in text, text
            pid, recovered = eventually(lambda: writer(1), "return from private tmux")
            assert recovered == tty and pid != inner[1]
            check_environment(initial_env, pid)
            print("OK: official Codex from previous tmux handoff returned to original Herdr pane")
        rc, text = f.switch(["switch", "beta", "--restart-sessions"], b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + session in text, text
        assert "Herdr tracking was not confirmed" not in text and "Launch environment changed" not in text, text
        second, tty2 = eventually(lambda: writer(2), "Herdr lost Codex after full switch")
        assert pid != second and tty == tty2
        check_environment(initial_env, second)
        before = [p.read_bytes() for p in (f.registry, f.main_auth)]
        rc, text = f.switch(["sessions", "--to", "alpha", "--pid", second], b"[y/N]", b"y\n")
        assert rc == 0 and "Verified resumed " + session in text, text
        assert "Herdr tracking was not confirmed" not in text and "Launch environment changed" not in text, text
        third, tty3 = eventually(lambda: writer(1), "Herdr lost Codex after selected move")
        assert third != second and tty == tty3
        check_environment(initial_env, third)
        assert before == [p.read_bytes() for p in (f.registry, f.main_auth)]
        assert log.read_bytes().startswith(original)
        print("OK: real Herdr and native Codex kept agent status and UUID on the same PTY twice")
    finally:
        if server.poll() is None:
            server.terminate()
            server.wait(timeout=5)


def worker(binary, outer_pidns, outer_mntns, scenario, native, outer_netns, herdr, old_xswap):
    # Only enter test code after checking the actual kernel isolation. The test never
    # runs xswap's switch command in the original machine's process namespace.
    if (os.getpid() != 1 or os.readlink("/proc/self/ns/pid") == outer_pidns
            or os.readlink("/proc/self/ns/mnt") == outer_mntns
            or os.readlink("/proc/self") != "1"):
        raise RuntimeError("A new PID namespace, mount namespace and private /proc are required")
    if native and (not outer_netns or os.readlink("/proc/self/ns/net") == outer_netns):
        raise RuntimeError("The native client requires a separate network namespace")
    subprocess.run(["mount", "-t", "tmpfs", "-o", "mode=1777,size=128m", "tmpfs", "/tmp"],
                   cwd="/", check=True)
    with tempfile.TemporaryDirectory(prefix="xswap-restart-test-", dir="/tmp") as folder:
        fixture = Fixture(Path(folder), binary)
        fixture.old_xswap = old_xswap
        if native and herdr:
            return native_herdr(fixture, native, herdr, scenario == nested_herdr)
        if native:
            return native_handoff(fixture, native)
        source = SCRIPTS.parent / "tests/fixtures/restart_client.c"
        subprocess.run(["cc", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(fixture.fake)],
                       check=True, env=fixture.env)
        scenario(fixture)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=Path, default=SCRIPTS.parent / "target/release/xswap")
    parser.add_argument("--worker", nargs=2, help=argparse.SUPPRESS)
    parser.add_argument("--native-codex", type=Path, help="run the offline native smoke check instead of the C fixture suite")
    parser.add_argument("--herdr", type=Path, help="exercise --native-codex inside an isolated Herdr server")
    parser.add_argument("--old-xswap", type=Path, help="use an earlier xswap supervisor for Herdr upgrade tests")
    parser.add_argument("--outer-netns", help=argparse.SUPPRESS)
    scenarios = {"user-tmux": original_tmux, "user-tmux-v1": lambda f: original_tmux(f, True),
                 "detached-env": detached_context, "entrypoint": replaced_program,
                 "entrypoint-v1": lambda f: replaced_program(f, True),
                 "environment": project_context,
                 "environment-herdr": lambda f: project_context(f, True),
                 "environment-old": lambda f: project_context(f, False, True),
                 "environment-old-herdr": lambda f: project_context(f, True, True),
                 "herdr": herdr_handoff, "herdr-v1": lambda f: herdr_handoff(f, True),
                 "mixed": mixed_terminals, "nested": nested_herdr, "idle": idle_handoff, "failed-target": failed_target_launch, "rotation": login_rotation, "selected": selected_move, "rollback": rollback_stopped,
                 "handoff": exercise, "attach-failure": failed_attach, "upgrade": upgraded_executable,
                 "guardian": guardian_handoff, "detached-clean-exit": detached_clean_exit,
                 "ended-by-signal": ended_by_signal,
                 "ended-during-switch": ended_during_switch}
    parser.add_argument("--scenario", choices=scenarios, help="only run this isolated scenario")
    opts = parser.parse_args()
    if sys.platform != "linux":
        parser.error("Linux is required")
    binary = opts.binary.resolve(strict=True)
    native = opts.native_codex.absolute() if opts.native_codex else None
    if opts.herdr and not native:
        parser.error("--herdr needs --native-codex")
    if native:
        supported = ("herdr", "nested") if opts.herdr else ("handoff",)
        if opts.scenario and opts.scenario not in supported:
            parser.error("Supported native scenarios here are " + ", ".join(supported))
        for option, path in (("--native-codex", native), ("--herdr", opts.herdr)):
            if path is None:
                continue
            if Path("/tmp") in path.absolute().parents or Path("/tmp") in path.resolve().parents:
                parser.error(f"{option} must be outside /tmp because the worker mounts a private /tmp")
            if not path.is_file() or not os.access(path, os.X_OK):
                parser.error(f"{option} requires an executable file")
        if native.resolve().name == "xswap":
            parser.error("--native-codex needs the official executable, not the xswap launcher")
    if opts.herdr and opts.scenario == "nested" and not opts.old_xswap:
        parser.error("the native nested test also requires --old-xswap")
    if opts.worker:
        worker(binary, *opts.worker, scenarios[opts.scenario or "handoff"], native, opts.outer_netns, opts.herdr, opts.old_xswap)
        return
    for program in ["unshare", "mount", "tmux"] + ([] if native else ["cc"]):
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
        isolate = ["unshare", "--user", "--map-root-user", "--pid", "--fork", "--mount-proc"]
        worker_args = [sys.executable, scripts / "test_restart_sessions.py", executable, "--worker",
                       os.readlink("/proc/self/ns/pid"), os.readlink("/proc/self/ns/mnt")]
        if opts.old_xswap:
            previous = stage / "old"
            previous.mkdir()
            worker_args += ["--old-xswap", shutil.copy(opts.old_xswap, previous / "xswap")]
        if opts.herdr:
            worker_args += ["--herdr", opts.herdr.absolute()]
        if native:
            if opts.scenario:
                worker_args += ["--scenario", opts.scenario]
            subprocess.run([*isolate, "--net", *worker_args, "--native-codex", native, "--outer-netns",
                            os.readlink("/proc/self/ns/net")], cwd=stage, check=True)
            return
        for case in ([opts.scenario] if opts.scenario else scenarios):
            subprocess.run([*isolate, *worker_args, "--scenario", case], cwd=stage, check=True)


if __name__ == "__main__":
    main()
