#!/usr/bin/env python3
"""Exercise run --pick and the clickable dashboard on a POSIX pseudo-terminal."""
from contextlib import contextmanager
import base64
import errno
import faulthandler
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import traceback
import unittest

BINARY = Path(__file__).resolve().parents[1] / "target/debug/xswap"
GLOBAL_SWITCH = "Switch running sessions too" if sys.platform.startswith("linux") else "Switch main Codex login"
SCOPE_TITLE = "Where should this account be used?"


def own_terminal():
    # Started in the background, a shell's child ignores Ctrl-C and hands that on.
    for ended_by in (signal.SIGINT, signal.SIGQUIT):
        signal.signal(ended_by, signal.SIG_DFL)
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def run_terminal_child(argv):
    # Darwin revokes the slave when its controlling session leader exits. Keep
    # the session alive while the command runs and check its terminal modes here.
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    original = termios.tcgetattr(0)
    signal.signal(signal.SIGINT, lambda *_: None)  # The command gets the default on exec.
    status = subprocess.run(argv).returncode
    if termios.tcgetattr(0) != original:
        print("command left its terminal modes changed", file=sys.stderr, flush=True)
        return 125
    if os.isatty(1):
        termios.tcdrain(1)
    return status if status >= 0 else 128 - status


def terminal_command(argv, **kwargs):
    if sys.platform == "darwin":
        return subprocess.Popen([sys.executable, __file__, "--terminal-child", *argv],
                                start_new_session=True, **kwargs)
    return subprocess.Popen(argv, preexec_fn=own_terminal, **kwargs)


def stop_terminal(child):
    if child.poll() is None:
        # Also terminate the command being driven by the test session leader.
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except PermissionError:
            # Darwin may already be tearing down the controlling process group.
            child.kill()


@contextmanager
def attached_terminal(argv, env, *, size=None, stdout=None):
    master, slave = pty.openpty()
    child = None
    try:
        if size is not None:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", *size, 0, 0))
        original = termios.tcgetattr(slave)
        child = terminal_command(argv, env=env, stdin=slave, stderr=slave,
                                 stdout=slave if stdout is None else stdout)
        yield child, master, slave, original
    finally:
        failure = sys.exc_info()[1]
        if failure is not None and os.environ.get("CI"):
            traceback.print_exception(type(failure), failure, failure.__traceback__, file=sys.stderr)
        if child is not None:
            stop_terminal(child)
        # Release both ends before waiting. BSD can hold an exiting PTY writer
        # in terminal drain until the master has been closed.
        os.close(master)
        os.close(slave)
        if child is not None:
            if child.stdout is not None:
                child.stdout.close()
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                if failure is None:
                    raise
                print("PTY child did not exit within 3s of cleanup", file=sys.stderr, flush=True)


class Accounts(unittest.TestCase):
    def setUp(self):
        if os.environ.get("CI"):
            faulthandler.dump_traceback_later(120, exit=True)
            self.addCleanup(faulthandler.cancel_dump_traceback_later)
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        main = root / "main"
        self.registry = root / "registry"
        self.registry.mkdir(mode=0o700)
        main.mkdir(mode=0o700)
        accounts = []
        for slot in (1, 2):
            home = root / str(slot)
            home.mkdir(mode=0o700)
            email = "demo@example.test"
            user = f"member-{slot}"
            claim = base64.urlsafe_b64encode(json.dumps({"email": email, "https://api.openai.com/auth": {"chatgpt_user_id": user}}).encode()).decode().rstrip("=")
            tokens = dict(account_id="same-workspace", access_token="fake", refresh_token="fake",
                          id_token=f"demo.{claim}.demo")
            auth = json.dumps({"tokens": tokens})
            (home / "auth.json").write_text(auth)
            (home / "auth.json").chmod(0o600)
            if slot == 1:
                (main / "auth.json").write_text(auth)
                (main / "auth.json").chmod(0o600)
            accounts.append(dict(number=slot, alias=None, home=str(home), managed=False,
                                 shareHistory=False, identity=dict(accountId="same-workspace", userId=user, email=email)))
        self.saved = self.registry / "accounts.json"
        self.saved.write_text(json.dumps(dict(schemaVersion=1, mainHome=str(main), nextNumber=3,
                                              default=1, accounts=accounts)))
        self.saved.chmod(0o600)
        self.second = root / "2"
        bin_path = root / "fake-codex"
        bin_path.write_text('#!/bin/sh\nprintf "%s\\n" "$CODEX_HOME" "$@"\nexit 23\n')
        bin_path.chmod(0o700)
        self.env = dict(PATH=os.defpath, HOME=str(root), XSWAP_HOME=str(self.registry),
                        CODEX_HOME=str(main), XSWAP_CODEX_BIN=str(bin_path), XSWAP_STOP_CODEX="never")

    def command(self, *args):
        return subprocess.run([BINARY, *args], env=self.env, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=4)


class Picker(Accounts):
    def prompt(self, answer, while_waiting=None):
        argv = [BINARY, "run", "--pick", "--", "resume", "literal --switch-to"]
        with tempfile.TemporaryFile() as captured, attached_terminal(
            argv, self.env, stdout=captured
        ) as (child, master, slave, original):
            terminal = Terminal(master)
            terminal.wait("Enter to cancel")
            self.assertIn(b"user=member-1", terminal.data)
            self.assertIn(b"user=member-2", terminal.data)
            if while_waiting:
                while_waiting()
            os.write(master, answer)
            # Keep draining the PTY (stderr and echoed input) while the command
            # exits. On Darwin the controlling session can wait for that output.
            deadline = time.monotonic() + 5
            while child.poll() is None:
                self.assertLess(time.monotonic(), deadline, terminal.plain()[-1200:])
                terminal.read(0.05)
            captured.seek(0)
            out = captured.read()
            if sys.platform == "darwin":
                self.assertNotEqual(child.returncode, 125, "terminal modes were not restored")
            else:
                self.assertEqual(termios.tcgetattr(slave), original)
            return child.returncode, out.decode().splitlines()

    def test_select_and_cancel(self):
        before = self.saved.read_bytes()
        self.assertEqual(self.prompt(b"2\n"), (23, [str(self.second), "-c",
                         'cli_auth_credentials_store="file"', "--no-daemon", "resume", "literal --switch-to"]))
        for answer in (b"\n", b"\x04", b"invalid\n", b"999\n", b"\x03"):
            code, lines = self.prompt(answer)
            self.assertNotEqual(code, 0)
            self.assertEqual(lines, [])
        self.assertEqual(self.saved.read_bytes(), before)

    def test_stale_choice(self):
        def swap():
            result = self.command("swap", "1", "2")
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.prompt(b"2\n", swap), (1, []))

    def test_requires_terminal(self):
        result = self.command("run", "--pick")
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"requires a terminal", result.stderr)
        self.assertEqual(self.command("run", "--pick", "2").returncode, 2)


class Terminal:
    """Locate mouse targets in the actual crossterm frame (one-based SGR coordinates)."""
    position = re.compile(r"\x1b\[(\d+);(\d+)H")
    control = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")

    def __init__(self, master):
        self.master = master
        self.data = bytearray()
        self.since_input = 0

    def read(self, timeout):
        if not select.select([self.master], [], [], timeout)[0]:
            return False
        try:
            chunk = os.read(self.master, 65536)
        except OSError as error:
            if error.errno == errno.EIO:  # The PTY slave has closed.
                return False
            raise
        self.data.extend(chunk)
        return bool(chunk)  # EOF may keep the master readable on BSD.

    def wait(self, label, timeout=5):
        end = time.monotonic() + timeout
        while label.encode() not in self.data[self.since_input:]:
            if time.monotonic() >= end or not self.read(max(0, end - time.monotonic())):
                raise AssertionError(f"Missing {label!r}: {self.plain()[-1000:]}")

    def control_free(self, frame):
        return self.control.sub("", frame)

    def plain(self):
        return self.control.sub("", self.data.decode(errors="replace"))

    def send(self, value):
        self.since_input = len(self.data)
        os.write(self.master, value)

    def partial_frame(self):
        """Most recently received bytes, including an unfinished paint, for diagnostics."""
        frame = self.data.rsplit(b"\x1b[2J", 1)[-1]
        return self.control.sub("", frame.decode(errors="replace"))

    def painted_frames(self):
        """Only inspect a redraw once the renderer has reached the footer row."""
        footer = f"\x1b[{os.get_terminal_size(self.master).lines};".encode()
        end = time.monotonic() + 5
        while True:
            _, clear, raw = self.data[self.since_input:].rpartition(b"\x1b[2J")
            if clear and footer in raw:
                yield raw.decode(errors="replace")
            if time.monotonic() >= end or not self.read(max(0, end - time.monotonic())):
                break

    def frame_containing(self, text="", *, styled=False):
        for frame in self.painted_frames():
            plain = self.control.sub("", frame)
            if text in plain:
                return frame if styled else plain
        raise AssertionError(f"No painted frame containing {text!r}: {self.partial_frame()}")

    def wait_focused(self, label):
        """Wait for a fresh frame with the picker's focus marker on the label's row."""
        for frame in self.painted_frames():
            chunks = self.position.split(frame)
            marked, labelled = set(), set()
            for y, x, contents in zip(chunks[1::3], chunks[2::3], chunks[3::3]):
                text = self.control.sub("", contents)
                if x == "1" and text == "▌":
                    marked.add(y)
                if label in text:
                    labelled.add(y)
            if marked & labelled:
                return
        raise AssertionError(f"No focus on {label!r}: {self.partial_frame()}")

    def open_picker(self, action):
        # A mouse-down can repaint the home menu before mouse-up opens the
        # picker. Wait for its title before looking for repeated account names.
        titles = {
            "Switch account...": "Switch to which account?",
            "Reset...": "Reset · choose an account",
            "Run Codex...": "Run Codex with which account?",
            "Run restartable Codex...": "Run restartable Codex with which account?",
            "Disable / enable account...": "Enable or disable which account?",
            "Remove account...": "Remove which account?",
        }
        self.click(action)
        self.frame_containing(titles[action])

    def mouse_target(self, label, *, within_text=False):
        for frame in self.painted_frames():
            chunks = self.position.split(frame)
            cells = list(zip(chunks[1::3], chunks[2::3], chunks[3::3]))
            # A confirmation title and its button may share a label. Menu items
            # are painted below their headings, and the summary is painted first.
            for row, col, contents in reversed(cells):
                text = self.control.sub("", contents)
                offset = text.find(label)
                if offset >= 0 and (text.strip() == label or within_text or label.startswith("slot-")):
                    return int(col) + offset, int(row)
        raise AssertionError(f"Missing click target {label!r}: {self.partial_frame()}")

    def click(self, label, *, within_text=False):
        x, y = self.mouse_target(label, within_text=within_text)
        self.send(f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode())

    def drag_back(self, button, through):
        x, y = self.mouse_target(button)
        other_x, other_y = self.mouse_target(through)
        self.send((f"\x1b[<0;{x};{y}M\x1b[<32;{other_x};{other_y}M"
                   f"\x1b[<32;{x};{y}M\x1b[<0;{x};{y}m").encode())


def switch_snapshot(fixture):
    from demo_workflows import demo_usage
    snapshot = fixture.root / "dashboard-quotas.json"
    snapshot.write_text(json.dumps(demo_usage(json.loads(fixture.registry.read_text())["accounts"])))
    return snapshot


def blocked_switch_in_dashboard(fixture, blocked_pids, *, future_only=False):
    argv = [fixture.binary, "tui", "--from-json", switch_snapshot(fixture)]
    with attached_terminal(argv, fixture.env, size=(30, 100)) as (child, master, slave, original):
        t = Terminal(master)
        t.open_picker("Switch account...")
        t.click("beta@example.test", within_text=True)
        t.click(GLOBAL_SWITCH)
        t.wait("Sessions that need manual attention")
        t.wait_focused("Back")
        t.since_input = len(t.data)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 13, 52, 0, 0))
        page = t.frame_containing("PgUp/PgDn")
        seen = page
        for _ in range(len(blocked_pids) * 4 + 4):
            t.send(b"\x1b[6~")
            following = t.frame_containing("PgUp/PgDn")
            if following == page:
                break
            seen += following
            page = following
        for pid in blocked_pids:
            assert f"PID {pid}" in seen, seen
        t.click("New launches only" if future_only else "Back")
        t.wait("Switch account...")
        t.send(b"q")
        assert child.wait(timeout=5) == 0
        assert termios.tcgetattr(slave) == original


def switch_in_dashboard(fixture, session_ids, *, approve):
    """Drive the real mouse confirmation with the restart suite's isolated clients."""
    snapshot = switch_snapshot(fixture)
    originals = [path.read_bytes() for path in (fixture.registry, fixture.main_auth)]
    master, slave = pty.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
        original_modes = termios.tcgetattr(slave)
        with subprocess.Popen([fixture.binary, "tui", "--from-json", snapshot], env=fixture.env,
                              cwd=fixture.root, stdin=slave, stdout=slave, stderr=slave,
                              preexec_fn=own_terminal) as child:
            t = Terminal(master)
            try:
                t.wait("Switch account...")
                t.click("Theme...")
                t.click("Tide")
                t.wait("Switch account...")
                t.open_picker("Switch account...")
                t.click("beta@example.test", within_text=True)
                x, y = t.mouse_target(GLOBAL_SWITCH)
                click = f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode()
                t.send(click if approve else click * 2)
                t.wait("Restart & resume")
                assert "\x1b[38;5;116m" in t.frame_containing("Restart & resume", styled=True)
                for session_id in session_ids:
                    assert session_id in t.frame_containing(), t.frame_containing()
                assert "current turns and tools" in t.frame_containing()
                if approve:
                    t.send(b"\x1b[B\x1b[200~ignored\r\x1b[201~")
                    t.wait_focused("Cancel")
                    t.drag_back("Restart & resume", "Cancel")
                    t.wait_focused("Cancel")
                    x, y = t.mouse_target("Restart & resume")
                    t.send(f"\x1b[<0;{x+4};{y}M\x1b[<0;{x+4};{y}m".encode())
                else:
                    # Ordinary pasted characters must disarm an affirmative selection.
                    t.send(b"\x1b[Bignored\r")
                # The namespace's PID 1 is this test process. Reap our old
                # children so exited Codex sessions disappear from /proc.
                deadline = time.monotonic() + 30
                while b"[I] Details" not in t.data[t.since_input:]:
                    for old in fixture.old_clients:
                        old.poll()
                    if time.monotonic() > deadline:
                        raise AssertionError(t.plain()[-1800:])
                    t.read(0.04)
                t.click("[I] Details", within_text=True)
                t.wait("Press Enter to return")
                if approve:
                    assert f"Resumed {len(session_ids)} session(s) on slot 2" in t.plain(), t.plain()[-1800:]
                else:
                    assert "cancelled" in t.plain(), t.plain()[-1800:]
                    assert all(old.poll() is None for old in fixture.old_clients)
                    assert originals == [path.read_bytes() for path in (fixture.registry, fixture.main_auth)]
                t.send(b"\r")
                t.wait("Switch account...")
                t.send(b"q")
                assert child.wait(timeout=5) == 0
                assert termios.tcgetattr(slave) == original_modes
                return t.plain()
            finally:
                if child.poll() is None:
                    child.kill()
    finally:
        os.close(slave)
        os.close(master)


class Dashboard(Accounts):
    def setUp(self):
        super().setUp()
        registry = json.loads(self.saved.read_text())
        for a in registry["accounts"]:
            a["alias"] = f"slot-{a['number']}"
        self.saved.write_text(json.dumps(registry))

    @contextmanager
    def screen(self, *args, width=100, height=25):
        # The dashboard opens only with its own command; a bare xswap prints usage.
        args = args or ("tui",)
        env = dict(self.env, TERM="xterm-256color")
        env.setdefault("HTTPS_PROXY", "http://127.0.0.1:9")
        with attached_terminal([BINARY, *args], env, size=(height, width)) as (child, master, slave, original):
            terminal = Terminal(master)
            terminal.frame_containing("Switch account...")
            self.assertIn(b"\x1b[?1049h", terminal.data)
            try:
                yield terminal
            except Exception:
                if os.environ.get("CI"):
                    print("Last PTY frame:", terminal.partial_frame()[-1800:], file=sys.stderr, flush=True)
                raise
            deadline = time.monotonic() + 5
            while child.poll() is None:
                self.assertLess(time.monotonic(), deadline, terminal.plain()[-1200:])
                terminal.read(0.05)
            self.exitcode = child.returncode
            while terminal.read(0):
                pass
            self.output = bytes(terminal.data)
            if sys.platform == "darwin":
                self.assertNotEqual(child.returncode, 125, "terminal modes were not restored")
            else:
                self.assertEqual(termios.tcgetattr(slave), original)
            for restore in (b"\x1b[?1049l", b"\x1b[?1006l", b"\x1b[?25h"):
                self.assertIn(restore, self.output)

    def test_click_account_and_run(self):
        before = self.saved.read_bytes()
        with self.screen() as t:
            t.open_picker("Run Codex...")
            t.click("slot-2")
        self.assertEqual(self.exitcode, 23, self.output)
        self.assertIn(os.fsencode(self.second) + b"\r\n-c\r\n", self.output)
        self.assertEqual(self.saved.read_bytes(), before)

    @unittest.skipUnless(sys.platform.startswith("linux"), "restartable Codex requires Linux")
    def test_click_restartable_run_uses_selected_account_and_shared_history(self):
        with self.screen() as t:
            t.open_picker("Run restartable Codex...")
            t.click("slot-2")
        self.assertEqual(self.exitcode, 23, self.output)
        self.assertIn(os.fsencode(self.second) + b"\r\n-c\r\n", self.output)
        self.assertIn(b"--no-daemon\r\n", self.output)
        registry = json.loads(self.saved.read_text())
        self.assertTrue(registry["accounts"][1]["shareHistory"])
        self.assertEqual(registry["default"], 1)

    def test_theme_selection_and_keyboard_navigation(self):
        with self.screen() as t:
            t.wait("Switch account...")
            original = t.frame_containing("Switch account...", styled=True).encode()
            t.click("Theme...")
            t.wait("Tide")
            self.assertNotIn("demo@example.test", t.frame_containing())
            t.click("Tide")
            t.wait("Switch account...")
            changed = t.frame_containing("Switch account...", styled=True).encode()
            # Graphite and Tide have different foregrounds on the focus marker.
            def marker_color(data):
                before_marker = data.split("▌".encode())[-2]
                return re.findall(rb"\x1b\[38;5;(\d+)m", before_marker)[-1]
            self.assertNotEqual(marker_color(original), marker_color(changed))
            # Home first focuses Switch, then Down selects Watch.
            t.send(b"\x1b[H\x1b[B\r")
            t.wait("watching all accounts")
            t.send(b"\x1b")
            t.wait("Switch account...")
            t.click("Theme...")
            t.click("Graphite")
            t.wait("Switch account...")
            t.click("Quit")
        self.assertEqual(self.exitcode, 0, self.output)

    def test_resize_and_navigation_in_short_terminal(self):
        with self.screen() as t:
            for rows, cols, marker in [(12, 40, "Resize to 46"), (13, 46, "Switch account..."),
                                       (25, 100, "Watch accounts")]:
                t.since_input = len(t.data)
                fcntl.ioctl(t.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
                t.wait(marker)
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_account_action_confirmations_identify_member_and_cancel(self):
        before = self.saved.read_bytes()
        with self.screen(width=52, height=16) as t:
            for shortcut, picker, dialog in [
                (b"s", "Switch to which account?", SCOPE_TITLE),
                (b"d", "Enable or disable which account?", "Confirm account change"),
                (b"m", "Remove which account?", "Confirm removal"),
            ]:
                t.send(shortcut)
                t.wait(picker)
                t.send(b"\x1b[F\x1b[A\r")  # Back -> second account -> its confirmation
                t.wait(dialog)
                t.wait("member-2")
                self.assertIn("#2", t.frame_containing())
                t.send(b"\r")  # The default choice is Cancel
                t.wait(picker)
                t.send(b"\x1b")
                t.wait("menu")  # The selected menu item may be below the first page.
            t.send(b"q")
        self.assertEqual(self.saved.read_bytes(), before)
        self.assertEqual(self.exitcode, 0)

    def test_refresh_retries_after_busy_registry(self):
        with self.screen() as t:
            t.click("Watch accounts")
            t.wait("watching all accounts")
            with (self.registry / "registry.lock").open("rb") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                t.send(b"r")
                t.wait("Press R to retry", timeout=10)
                self.assertIn("watching all accounts", t.frame_containing())
            t.send(b"r")
            t.wait("R refresh")
            self.assertNotIn("Press R to retry", t.frame_containing())
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_refresh_after_external_slot_move(self):
        with self.screen() as t:
            t.open_picker("Run Codex...")
            t.wait("slot-2")
            moved = self.command("swap", "1", "2")
            self.assertEqual(moved.returncode, 0, moved.stderr)
            t.send(b"r")
            # The list is first painted as it was; a click on that one would meet the other account.
            self.assertTrue(any(frame.index("slot-2") < frame.index("slot-1")
                                for frame in map(t.control_free, t.painted_frames())
                                if "slot-1" in frame and "slot-2" in frame), t.partial_frame())
            self.assertNotIn(b"\x1b[?1049l", t.data)
            t.click("slot-2")
        self.assertEqual(self.exitcode, 23, self.output)
        self.assertIn(os.fsencode(self.second) + b"\r\n-c\r\n", self.output)

    def test_watch_keeps_roster_readings_and_selection_on_snapshot_failure(self):
        from demo_workflows import demo_usage
        accounts = json.loads(self.saved.read_text())["accounts"]
        report = demo_usage(accounts)
        for row, account in zip(report["accounts"], accounts):
            row.update(account["identity"])
        snapshot = self.registry.parent / "watch.json"
        snapshot.write_text(json.dumps(report))
        with self.screen("tui", "--from-json", snapshot) as t:
            t.send(b"w")
            t.wait("watching all accounts")
            t.click("32% left", within_text=True)
            t.wait_focused("slot-2")
            snapshot.unlink()
            t.send(b"r")
            t.wait("open usage snapshot")
            t.wait_focused("32% left")
            moved = self.command("swap", "1", "2")
            self.assertEqual(moved.returncode, 0, moved.stderr)
            renamed = self.command("rename", "1", "renamed")
            self.assertEqual(renamed.returncode, 0, renamed.stderr)
            t.send(b"r")
            t.wait("Press R to retry")
            t.wait_focused("slot-2")
            self.assertIn("32% left", t.frame_containing())
            self.assertNotIn("renamed", t.frame_containing())

            for row in report["accounts"]:
                row["number"] = 3 - row["number"]
            weekly = report["accounts"][1]["usage"]["windows"][0]
            weekly.update(remainingPercent=59, usedPercent=41)
            snapshot.write_text(json.dumps(report))
            t.click("R refresh", within_text=True)
            t.wait_focused("renamed")
            t.wait_focused("59% left")
            self.assertNotIn("Press R to retry", t.frame_containing())
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_paged_picker_acts_only_on_visible_cards(self):
        from demo_workflows import demo_usage
        registry = json.loads(self.saved.read_text())
        for number in range(3, 11):
            home = self.registry.parent / str(number)
            home.mkdir(mode=0o700)
            registry["accounts"].append(dict(
                number=number, alias=f"slot-{number}", home=str(home), managed=False,
                shareHistory=False, enabled=True,
                identity=dict(accountId=f"workspace-{number}", userId=f"member-{number}",
                              email=f"member{number}@example.test"),
            ))
        registry["nextNumber"] = 11
        self.saved.write_text(json.dumps(registry))
        report = demo_usage(registry["accounts"][:1])
        template = report["accounts"][0]
        report["accounts"] = [dict(template, number=a["number"], alias=a["alias"], **a["identity"])
                              for a in registry["accounts"]]
        # The first account's quota details span several Watch viewports.
        report["accounts"][0]["usage"] = dict(template["usage"], warnings=[
            f"Quota note {i:02d}" for i in range(40)
        ])
        snapshot = self.registry.parent / "many-accounts.json"
        snapshot.write_text(json.dumps(report))
        with self.screen("tui", "--from-json", snapshot, width=80, height=20) as t:
            # Scroll the compact home below the first account, then pick a card.
            for _ in range(10):
                t.send(b"\x1b[6~")
                frame = t.frame_containing("Q quit")
                visible = re.findall(r"slot-\d+", frame)
                if visible and "slot-1" not in visible:
                    break
            self.assertTrue(visible)
            chosen = visible[-1]
            self.assertNotIn("slot-1", visible)
            t.click(chosen)
            t.wait("watching all accounts")
            t.wait_focused(f"[{chosen}]")
            t.send(b"\x1b[F")  # The last Watch item is the last account.
            t.wait_focused("[slot-10]")
            t.send(b"\x1b[H")
            t.wait_focused("[slot-1]")
            frame = t.frame_containing("Esc back")
            first_page = re.findall(r"Quota note \d+", frame)
            self.assertTrue(first_page, t.frame_containing())
            t.send(b"\x1b[6~")
            frame = t.frame_containing("Esc back")
            second_page = re.findall(r"Quota note \d+", frame)
            self.assertTrue(second_page, t.frame_containing())
            self.assertNotIn(first_page[0], second_page)
            t.wait_focused(second_page[0])
            t.send(b"\x1b[<65;8;8M")  # Wheel down within the oversized card.
            self.assertNotIn(second_page[0], t.frame_containing("Esc back"))
            t.send(b"\x1b[B")
            t.wait_focused("[slot-2]")
            t.send(b"q")
        with self.screen("tui", "--from-json", snapshot, width=80, height=13) as t:
            t.open_picker("Switch account...")
            t.wait("Switch to which account?")
            t.send(b"\x1b[6~")  # Page down far enough to scroll off the first card.
            frame = t.frame_containing("Esc back")
            visible = set(re.findall(r"slot-\d+", frame))
            self.assertTrue(visible)
            self.assertNotIn("slot-1", visible)
            t.send(b"\r")  # Reveal the hidden selection without executing it.
            t.wait("slot-1")
            t.wait("Esc back")
            self.assertIn("Switch to which account?", t.frame_containing())
            self.assertNotIn(GLOBAL_SWITCH, t.frame_containing())
            t.send(b"\r")
            t.wait(GLOBAL_SWITCH)
            t.wait("slot-1")
            t.send(b"\x1b")
            t.wait("Switch to which account?")
            t.send(b"\x1b[F")  # End lands on Back.
            t.wait("Back")
            t.send(b"\x1b[A")  # Up lands on the final account.
            t.wait("slot-10")
            t.send(b"\r")
            t.wait(GLOBAL_SWITCH)
            t.wait("#10")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_double_click_on_account_row_cannot_also_confirm_removal(self):
        from demo_workflows import demo_usage
        accounts = json.loads(self.saved.read_text())["accounts"]
        report = demo_usage(accounts)
        for row, account in zip(report["accounts"], accounts):
            row.update(account["identity"])
        snapshot = self.registry.parent / "double-click.json"
        snapshot.write_text(json.dumps(report))
        original = self.saved.read_bytes()
        with self.screen("tui", "--from-json", snapshot, width=78, height=40) as t:
            t.send(b"m")
            t.wait("Remove which account?")
            t.wait("Esc back")
            # Choose a height where slot 2 and the confirmation's affirmative
            # button overlap, even if the contents of the cards change.
            _, second_row = t.mouse_target("slot-2")
            row = max(12, second_row)
            t.since_input = len(t.data)
            fcntl.ioctl(t.master, termios.TIOCSWINSZ, struct.pack("HHHH", row + 1, 78, 0, 0))
            t.wait("Esc back")
            self.assertEqual(t.mouse_target("slot-2")[1], second_row)
            click = f"\x1b[<0;7;{row}M\x1b[<0;7;{row}m".encode()
            t.send(click * 2)
            t.wait("Confirm removal")
            self.assertEqual(t.mouse_target("Confirm removal")[1], row)
            # Enter must still be choosing Cancel after the queued click.
            t.send(b"\r")
            t.wait("Remove which account?")
            self.assertEqual(self.saved.read_bytes(), original)
            t.send(b"\x1b[H")
            t.wait("Esc back")
            t.send(click)
            t.wait("Confirm removal")
            time.sleep(0.55)
            t.send(click)
            t.wait("Removed slot 2")
            self.assertEqual([a["number"] for a in json.loads(self.saved.read_text())["accounts"]], [1])
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_drag_off_and_back_cancels_removal_press(self):
        original = self.saved.read_bytes()
        with self.screen() as t:
            t.send(b"m\x1b[B\r")
            t.wait("Confirm removal")
            t.drag_back("Confirm removal", "Cancel")
            t.wait_focused("Cancel")
            t.send(b"\r")
            t.wait("Remove which account?")
            self.assertEqual(self.saved.read_bytes(), original)
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_click_to_change_only_launch_default(self):
        before = self.saved.read_bytes()
        main_auth = Path(self.env["CODEX_HOME"], "auth.json")
        credentials = main_auth.read_bytes()
        with self.screen() as t:
            t.open_picker("Switch account...")
            t.click("slot-2")
            t.click("Cancel")
            t.wait("Back")
            self.assertEqual(self.saved.read_bytes(), before)
            t.click("slot-2")
            t.click("New launches only")
            t.wait("New launches default to slot 2")
            t.wait("main login")
            t.wait("● launch default")
            self.assertEqual(json.loads(self.saved.read_text())["default"], 2)
            t.click("Quit")
        self.assertEqual(self.exitcode, 0, self.output)
        self.assertEqual(main_auth.read_bytes(), credentials)

    def test_external_switch_updates_idle_dashboard(self):
        with self.screen() as t:
            registry = json.loads(self.saved.read_text())
            registry["default"] = 2
            self.saved.write_text(json.dumps(registry))
            frame = t.frame_containing("● launch default")
            self.assertRegex(frame, r"slot-1.*main login.*slot-2.*● launch default")
            t.since_input = len(t.data)
            main_auth = Path(self.env["CODEX_HOME"], "auth.json")
            main_auth.write_bytes((self.second / "auth.json").read_bytes())
            frame = t.frame_containing("● main + default")
            self.assertIn("slot-2", frame)
            self.assertNotIn("● launch default", frame)
            t.send(b"q")

    def test_default_roles_and_stale_snapshot_recovery(self):
        from demo_workflows import demo_usage
        registry = json.loads(self.saved.read_text())
        path = self.registry.parent / "changes.json"
        data = json.dumps(demo_usage(registry["accounts"]))
        path.write_text(data)
        with self.screen("tui", "--from-json", path) as t:
            path.unlink()
            registry["default"] = 2
            self.saved.write_text(json.dumps(registry))
            frame = t.frame_containing("Stale as of")
            self.assertNotIn("● launch default", frame)
            path.write_text(data)
            self.assertNotIn("Stale as of", t.frame_containing("● launch default"))
            t.send(b"q")
        accounts = json.loads(self.command("list", "--json").stdout)["accounts"]
        self.assertEqual([(a["isMainLogin"], a["isLaunchDefault"], a["isDefault"])
                          for a in accounts], [(True, False, True), (False, True, False)])

    def test_switch_scope_keyboard_on_small_terminal(self):
        main_auth = Path(self.env["CODEX_HOME"], "auth.json")
        credentials = main_auth.read_bytes()
        with self.screen(width=46, height=16) as t:
            t.open_picker("Switch account...")
            t.send(b"\x1b[B\r")
            t.wait_focused("Cancel")
            t.mouse_target(GLOBAL_SWITCH)
            t.mouse_target("New launches only")
            t.send(b"\x1b[B\x1b[B")
            t.wait_focused("New launches only")
            t.send(b"\x07")
            t.wait("Switch account...")
            self.assertEqual(json.loads(self.saved.read_text())["default"], 2)
            self.assertEqual(main_auth.read_bytes(), credentials)
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)
        result = self.command("run", "--", "--version")
        self.assertEqual(result.returncode, 23, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], os.fsencode(self.second))

    def test_text_cannot_confirm_global_switch(self):
        registry = json.loads(self.saved.read_text())
        registry["default"] = 2
        self.saved.write_text(json.dumps(registry))
        before = self.saved.read_bytes()
        for text in (b"system", b"\x1b[200~system\x1b[201~"):
            with self.subTest(text=text):
                with self.screen() as t:
                    t.open_picker("Switch account...")
                    t.click("slot-1")
                    t.wait(GLOBAL_SWITCH)
                    t.send(b"\x1b[B" + text + b"\r")
                    t.wait("Switch to which account?")
                    t.send(b"q")
                self.assertEqual(self.exitcode, 0, self.output)
                self.assertEqual(self.saved.read_bytes(), before)
                self.assertIn(b"\x1b[?2004l", self.output)
        with self.screen() as t:
            t.open_picker("Switch account...")
            t.click("slot-1")
            t.wait(GLOBAL_SWITCH)
            # Default focus in the confirmation menu is Cancel.
            t.send(b"\r")
            t.wait("Back")
            self.assertEqual(self.saved.read_bytes(), before)
            t.click("slot-1")
            t.wait(GLOBAL_SWITCH)
            t.send(b"\x07")  # No scope selected yet.
            t.wait_focused("Cancel")
            self.assertEqual(self.saved.read_bytes(), before)
            t.send(b"\x1b[B\x1b[B\x07")
            t.wait("New launches default to slot 1")
            self.assertEqual(json.loads(self.saved.read_text())["default"], 1)
            t.send(b"q")

    def test_quit_and_interrupt(self):
        before = self.saved.read_bytes()
        for key in (b"q", b"\x03"):
            with self.subTest(key=key):
                with self.screen() as t:
                    t.send(key)
                self.assertEqual(self.exitcode, 0, self.output)
                self.assertEqual(self.saved.read_bytes(), before)

    def test_reassigned_slot(self):
        for action, confirm in [("Run Codex...", None), ("Switch account...", GLOBAL_SWITCH),
                                ("Switch account...", "New launches only"),
                                ("Remove account...", "Confirm removal")]:
            with self.subTest(action=action):
                with self.screen() as t:
                    t.open_picker(action)
                    t.wait("slot-2")
                    if confirm:
                        t.click("slot-2")
                        t.wait(confirm)
                    swapped = self.command("swap", "1", "2")
                    self.assertEqual(swapped.returncode, 0, swapped.stderr)
                    before = self.saved.read_bytes()
                    t.click(confirm or "slot-2")
                    t.wait("changed")
                    t.send(b"q")
                self.assertEqual(self.exitcode, 0, self.output)
                self.assertEqual(before, self.saved.read_bytes())

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux session discovery")
    def test_sessions_handles_closed_reader(self):
        reader, writer = os.pipe()
        os.close(reader)
        with os.fdopen(writer, "wb") as pipe:
            result = subprocess.run([BINARY, "sessions"], env=self.env,
                                    stdout=pipe, stderr=subprocess.PIPE, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(b"panicked", result.stderr)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux session smoke tests")
    def test_native_smoke_rejects_unavailable_inputs_before_isolation(self):
        runner = Path(__file__).with_name("test_restart_sessions.py")
        with tempfile.TemporaryDirectory(dir="/tmp") as folder:
            hidden = Path(folder) / "client"
            hidden.symlink_to("/bin/true")
            for args, reason in [
                (["/bin/true", "--scenario", "guardian"], "Supported native scenarios"),
                (["/bin/true", "--herdr", "/bin/true", "--scenario", "idle"], "Supported native scenarios"),
                (["/bin/true", "--herdr", "/bin/true", "--scenario", "nested"], "--old-xswap"),
                ([hidden], "--native-codex must be outside /tmp"),
                (["/bin/true", "--herdr", hidden], "--herdr must be outside /tmp"),
            ]:
                with self.subTest(args=args):
                    result = subprocess.run([sys.executable, "-B", runner, BINARY, "--native-codex", *args],
                                            env=self.env, capture_output=True, text=True, timeout=5)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn(reason, result.stderr)

    def test_switch_rechecks_global_login(self):
        registry = self.saved.read_bytes()
        main_auth = Path(self.env["CODEX_HOME"], "auth.json")
        with self.screen() as t:
            t.open_picker("Switch account...")
            t.click("slot-1")
            t.wait(GLOBAL_SWITCH)
            new_login = (self.second / "auth.json").read_bytes()
            main_auth.write_bytes(new_login)
            t.send(b"\x1b[B\x07")
            t.wait("changed")
            t.click("[I] Details", within_text=True)
            t.wait("Press Enter to return")
            self.assertIn("Select the account and confirm again.", t.plain())
            t.send(b"\r")
            t.wait("Switch account...")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)
        self.assertEqual(main_auth.read_bytes(), new_login)
        self.assertEqual(self.saved.read_bytes(), registry)

    def test_future_switch_rechecks_launch_default(self):
        with self.screen() as t:
            t.open_picker("Switch account...")
            t.click("slot-1")
            t.wait_focused("Cancel")
            registry = json.loads(self.saved.read_text())
            registry["default"] = 2
            self.saved.write_text(json.dumps(registry))
            t.click("New launches only")
            t.wait("Launch default changed")
            self.assertEqual(json.loads(self.saved.read_text())["default"], 2)
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)

    def test_remove_only_unregisters_confirmed_owner(self):
        credential = self.second / "auth.json"
        history = self.second / "history.jsonl"
        history.write_bytes(b'{"fixture":"keep shared history"}\n')
        originals = {p: p.read_bytes() for p in [credential, history]}
        with self.screen() as t:
            t.open_picker("Remove account...")
            t.click("slot-2")
            t.click("Cancel")
            t.wait("Back")
            self.assertEqual(len(json.loads(self.saved.read_text())["accounts"]), 2)
            t.click("slot-2")
            t.wait("Confirm removal")
            t.wait("Esc back")
            self.assertNotIn("slot-1", t.frame_containing())
            self.assertNotIn("Watch accounts", t.frame_containing())
            t.click("Confirm removal")
            t.wait("Removed slot 2")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)
        self.assertEqual([a["number"] for a in json.loads(self.saved.read_text())["accounts"]], [1])
        for p, original in originals.items():
            self.assertEqual(p.read_bytes(), original)

    def test_add_from_empty_registry(self):
        self.saved.unlink()
        with self.screen() as t:
            t.click("Watch accounts")
            t.wait("watching all accounts")
            t.send(b"\x1b[B\x1b[F\x1b[6~\r")
            t.wait("Esc back")
            self.assertIn("No saved accounts", t.frame_containing())
            self.assertNotIn("▌", t.frame_containing())
            t.click("Esc back", within_text=True)
            t.wait_focused("Watch accounts")
            t.click("Add account...")
            t.click("Sign in to another account")
            t.wait("Email for the Codex account")
            t.send(b"test@example.test\n")
            t.wait("Codex login did not complete")
            t.wait("Switch account...")
            self.assertFalse(self.saved.exists())
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)

    def test_successful_login_returns_to_menu_with_new_owner(self):
        from demo_workflows import credentials
        auth = credentials("new-member")
        fixture = self.registry.parent / "new-auth.json"
        fixture.write_text(json.dumps(auth))
        self.env["DEMO_LOGIN_FILE"] = str(fixture)
        fake = Path(self.env["XSWAP_CODEX_BIN"])
        fake.write_text('#!/bin/sh\numask 077\ncp "$DEMO_LOGIN_FILE" "$CODEX_HOME/auth.json"\n')
        before = Path(self.env["CODEX_HOME"], "auth.json").read_bytes()
        with self.screen() as t:
            t.click("Add account...")
            t.click("Sign in to another account")
            t.wait("Email for the Codex account")
            t.send(b"new-member@example.test\n")
            t.wait("Account saved.")
            t.wait("Switch account...")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)
        saved = json.loads(self.saved.read_text())
        new = next(a for a in saved["accounts"] if a["identity"]["userId"] == "user-new-member")
        self.assertEqual(json.loads(Path(new["home"], "auth.json").read_text()), auth)
        self.assertEqual(Path(self.env["CODEX_HOME"], "auth.json").read_bytes(), before)

    def test_save_current_login_checks_original_backend(self):
        # Trigger validation before the machine-wide running-Codex check, so the
        # outcome is reproducible even when the developer is using Codex.
        before = self.saved.read_bytes()
        home = Path(self.env["CODEX_HOME"])
        (home / "config.toml").write_text('cli_auth_credentials_store = "keyring"\n')
        credentials = (home / "auth.json").read_bytes()
        with self.screen() as t:
            t.click("Add account...")
            t.wait("Save current login")
            self.assertNotIn("demo@example.test", t.frame_containing())
            t.click("Save current login")
            t.wait("keyring")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)
        self.assertEqual(before, self.saved.read_bytes())
        self.assertEqual(credentials, (home / "auth.json").read_bytes())

    def test_home_quota_bars_show_each_accounts_remaining_share(self):
        from demo_workflows import demo_usage

        accounts = json.loads(self.saved.read_text())["accounts"]
        path = self.registry.parent / "quota-bars.json"
        quota_line = re.compile(r"7d\s*([━─·]+)\s*(\d+(?:\.\d+)?%|\?) left")
        for width, amounts in [(46, (45, 67)), (80, (0, 100)), (80, (None, 67)), (110, (0.1, 99.9))]:
            with self.subTest(width=width, amounts=amounts):
                report = demo_usage(accounts)
                for row, account, amount in zip(report["accounts"], accounts, amounts):
                    row.update(account["identity"])
                    usage = row["usage"]
                    weekly = next(w for w in usage["windows"]
                                  if w["scope"] == "codex" and w["kind"] == "weekly")
                    if amount is None:
                        usage["unmeasuredWindows"] = [
                            {k: v for k, v in weekly.items() if k not in ("usedPercent", "remainingPercent", "pacing")}
                        ]
                        usage["windows"] = []
                    else:
                        weekly.update(remainingPercent=amount, usedPercent=100 - amount)
                        usage["windows"] = [weekly]
                path.write_text(json.dumps(report))
                with self.screen("tui", "--from-json", path, width=width, height=35) as t:
                    frame = t.frame_containing()
                    bars = quota_line.findall(frame)
                    labels = ["?" if amount is None else f"{amount}%" for amount in amounts]
                    self.assertEqual([label for _, label in bars], labels, frame)
                    self.assertEqual([len(bar) for bar, _ in bars], [20, 20])
                    for (bar, _), amount in zip(bars, amounts):
                        if amount is None:
                            self.assertEqual(set(bar), {"·"})
                        elif amount == 0:
                            self.assertEqual(bar, "─" * len(bar))
                        elif amount == 100:
                            self.assertEqual(bar, "━" * len(bar))
                        else:
                            self.assertRegex(bar, r"^━+─+$")
                            filled = len(bar) * amount / 100
                            self.assertAlmostEqual(bar.count("━"), min(max(1, filled), len(bar) - 1), delta=0.5)
                    t.click("━", within_text=True)
                    t.wait("watching all accounts")
                    watch_bars = quota_line.findall(t.frame_containing("Esc back"))
                    self.assertEqual([label for _, label in watch_bars], labels)
                    self.assertEqual(len(watch_bars[0][0]), len(watch_bars[1][0]))
                    if width == 110:
                        self.assertGreater(len(watch_bars[0][0]), 20)
                    t.send(b"q")
                self.assertEqual(self.exitcode, 0)

    def test_compact_accounts_keep_voucher_counts_and_quota_timers_on_their_rows(self):
        from demo_workflows import demo_usage
        registry = json.loads(self.saved.read_text())
        registry["default"] = 2
        accounts = registry["accounts"]
        accounts[0]["alias"], accounts[1]["alias"] = "research", "personal"
        accounts[0]["identity"]["email"] = "team-one@example.test"
        accounts[1]["identity"]["email"] = "team-two@example.test"
        self.saved.write_text(json.dumps(registry))
        (Path(self.env["CODEX_HOME"]) / "auth.json").write_bytes((self.second / "auth.json").read_bytes())
        report = demo_usage(accounts)
        credits, remaining = (3, 2), (55, 52)
        for row, account, count, left in zip(report["accounts"], accounts, credits, remaining):
            row.update(account["identity"])
            quota = row["usage"]
            week = next(w for w in quota["windows"] if w["scope"] == "codex" and w["kind"] == "weekly")
            week.update(remainingPercent=left, usedPercent=100 - left)
            quota.update(plan="pro", windows=[week], resetCreditsAvailable=count)
        path = self.registry.parent / "account-cards.json"
        path.write_text(json.dumps(report))

        with self.screen("tui", "--from-json", path, width=92, height=24) as t:
            t.wait("52% left")
            frame = t.frame_containing("52% left", styled=True)
            chunks = t.position.split(frame)
            rows = {}
            for y, x, content in zip(chunks[1::3], chunks[2::3], chunks[3::3]):
                rows.setdefault(int(y), []).append(t.control.sub("", content))
            for account, count, left in zip(accounts, credits, remaining):
                email = account["identity"]["email"]
                _, identity_y = t.mouse_target(email, within_text=True)
                self.assertNotIn(" " * 92, rows[identity_y], "account has a full-width heading band")
                title = "".join(rows[identity_y]).strip()
                self.assertRegex(title, rf"^{account['number']}\s+{re.escape(email)}\s+"
                                 rf"\[{account['alias']}\]\s+· pro\b")
                self.assertIn(f"Reset vouchers: {count}", title)
                self.assertEqual("● main + default" in title, account["number"] == 2)
                self.assertEqual("default" in title, account["number"] == 2)
                _, quota_y = t.mouse_target(f"{left}% left", within_text=True)
                self.assertEqual(quota_y, identity_y + 1)
                self.assertIn("Quota refills in ", "".join(rows[quota_y]))
            bars = re.findall(r"7d\s*([━─]+)", t.frame_containing())
            self.assertEqual(len(bars), 2)
            self.assertEqual(len(bars[0]), len(bars[1]))
            self.assertNotEqual(bars[0], bars[1], "55% and 52% must have distinct fills")
            _, second_y = t.mouse_target("team-two@example.test", within_text=True)
            _, first_quota = t.mouse_target("55% left", within_text=True)
            self.assertEqual(second_y, first_quota + 2)
            self.assertFalse("".join(rows.get(second_y - 1, [])).strip(), "accounts need blank spacing")
            t.send(f"\x1b[<0;8;{second_y - 1}M\x1b[<0;8;{second_y - 1}m".encode())
            t.wait("Switch account...")
            self.assertNotIn("watching all accounts", t.frame_containing())
            t.click("52% left", within_text=True)
            t.wait("watching all accounts")
            t.wait_focused("team-two@example.test")
            t.wait_focused("52% left")
            self.assertNotIn("Refresh quotas", t.frame_containing())
            _, refresh_y = t.mouse_target("R refresh", within_text=True)
            self.assertEqual(t.mouse_target("Esc back", within_text=True)[1], refresh_y)
            t.send(b"\x1b[A")
            t.wait_focused("team-one@example.test")
            t.click("52% left", within_text=True)
            t.wait_focused("team-two@example.test")
            t.send(b"\x1b")
            t.wait("Switch account...")
            t.send(b"q")

        with self.screen("tui", "--from-json", path, width=46, height=13) as t:
            t.wait("team-one@example.test")
            self.assertRegex(t.frame_containing(), r"7d\s*━+─+\s*55% left")
            for _ in range(8):
                if "personal" in t.frame_containing():
                    break
                t.send(b"\x1b[6~")
                t.wait("Switch account...")
            t.click("personal", within_text=True)
            t.wait("watching all accounts")
            t.send(b"q")

    def test_long_alias_and_wide_email_leave_status_and_picker_accessible(self):
        from demo_workflows import demo_usage
        registry = json.loads(self.saved.read_text())
        first, second = registry["accounts"]
        first.update(alias="research-" + "a" * 55, enabled=False)
        first["identity"]["email"] = "长期共享研究组" * 5 + "@example.test"
        second["alias"] = None
        second["identity"]["email"] = "备用研究账号" * 5 + "@example.test"
        self.saved.write_text(json.dumps(registry))
        report = demo_usage(registry["accounts"])
        for row, account in zip(report["accounts"], (first, second)):
            row.update(account["identity"])
        path = self.registry.parent / "wide-identity.json"
        path.write_text(json.dumps(report))
        with self.screen("tui", "--from-json", path, width=46, height=25) as t:
            t.open_picker("Switch account...")
            t.wait("research-")
            t.wait("disabled")
            t.wait("● main + default")
            t.wait("default")
            t.send(b"\r")
            t.wait("Switch to which account?")
            self.assertNotIn(GLOBAL_SWITCH, t.frame_containing())
            t.send(b"\x1b[F\x1b[A")
            t.wait("备用研究")
            t.click("备用研究", within_text=True)
            t.wait(GLOBAL_SWITCH)
            t.wait("#2")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_reset_credits_and_per_window_times_in_account_cards(self):
        from datetime import datetime, timedelta, timezone
        from demo_workflows import demo_usage

        accounts = json.loads(self.saved.read_text())["accounts"]
        report = demo_usage(accounts)
        fetched = datetime(2025, 1, 14, tzinfo=timezone.utc)
        path = self.registry.parent / "reset-snapshot.json"
        for row, account, credits in zip(report["accounts"], accounts, (3, 0)):
            row.update(account["identity"], fetchedAt=fetched.isoformat())
            row["usage"]["resetCreditsAvailable"] = credits
        first, second = (row["usage"] for row in report["accounts"])
        second["windows"] = second["windows"][:1]
        for window, seconds in zip(first["windows"] + second["windows"], (8100, 187200, 1200)):
            reset = fetched + timedelta(seconds=seconds)
            window.update(resetsAt=reset.isoformat(), resetsAtEpochSeconds=int(reset.timestamp()),
                          resetAfterSeconds=seconds)
        path.write_text(json.dumps(report))

        def check_cards(t):
            frame = t.frame_containing("(01-13 16:20 PST)")
            first_card, second_card = frame.split("slot-2", 1)
            first_card = first_card.split("slot-1", 1)[1]
            self.assertIn("Reset vouchers: 3", first_card)
            self.assertIn("Reset vouchers: 0", second_card)
            for card, readings in [(first_card, [("5h", "01-13 18:15 PST", "2h 15m"),
                                                ("7d", "01-15 20:00 PST", "2d 4h")]),
                                   (second_card, [("7d", "01-13 16:20 PST", "20m")])]:
                for i, (name, absolute, countdown) in enumerate(readings):
                    tail = card.split(name, 1)[1]
                    if i + 1 < len(readings):
                        tail = tail.split(readings[i + 1][0], 1)[0]
                    self.assertIn(f"Quota refills in {countdown}", tail)
                    self.assertIn(f"({absolute})", tail)

        with self.screen("tui", "--from-json", path, width=46, height=50) as t:
            check_cards(t)
            t.click("18:15 PST", within_text=True)
            t.wait("watching all accounts")
            check_cards(t)
            t.click("Esc back", within_text=True)
            t.open_picker("Switch account...")
            t.wait("PgUp/PgDn")
            check_cards(t)
            # The natural-reset timestamp is part of the second account's click target.
            t.click("16:20 PST", within_text=True)
            t.wait(GLOBAL_SWITCH)
            self.assertIn("slot-2", t.frame_containing())
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)

        # Old snapshots did not record reset credits. Unknown is different from 0.
        del first["resetCreditsAvailable"]
        first["windows"][0].update(resetsAt=None, resetsAtEpochSeconds=None, resetAfterSeconds=None)
        due = fetched - timedelta(minutes=1)
        first["windows"][1].update(resetsAt=due.isoformat(), resetsAtEpochSeconds=int(due.timestamp()),
                                   resetAfterSeconds=0)
        path.write_text(json.dumps(report))
        with self.screen("tui", "--from-json", path, width=96, height=40) as t:
            card = t.frame_containing().split("slot-2", 1)[0]
            self.assertIn("Reset vouchers: ?", card)
            self.assertNotIn("Reset vouchers: 0", card)
            self.assertIn("Quota refill time unknown", card)
            self.assertIn("Quota refill due", card)
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)

    def test_reset_watch_defaults_to_off(self):
        before = self.saved.read_bytes()
        main_auth = Path(self.env["CODEX_HOME"]) / "auth.json"
        login_before = main_auth.read_bytes()
        # Even an explicitly requested one-shot pass with no opted-in account
        # must finish offline and leave old registrations and logins untouched.
        output = self.command("reset", "watch", "--once")
        self.assertEqual(output.returncode, 0, output.stderr)
        self.assertEqual(before, self.saved.read_bytes())
        self.assertEqual(login_before, main_auth.read_bytes())

    def test_reset_monitor_recovers_from_a_busy_registry(self):
        self.assertEqual(self.command("list", "--json").returncode, 0)
        status = self.registry / "reset" / "last-check.json"
        with (self.registry / "registry.lock").open("rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with subprocess.Popen([BINARY, "reset", "watch"], env=self.env,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                  stderr=subprocess.DEVNULL) as monitor:
                try:
                    def wait_status(check):
                        end = time.monotonic() + 12
                        while time.monotonic() < end:
                            self.assertIsNone(monitor.poll(), "monitor exited during lock contention")
                            if status.exists() and check(json.loads(status.read_text())):
                                return
                            time.sleep(0.05)
                        self.fail("reset monitor status did not update")

                    wait_status(lambda s: bool(s.get("warning")))
                    fcntl.flock(lock, fcntl.LOCK_UN)
                    wait_status(lambda s: s.get("last_check") and not s.get("warning"))
                finally:
                    monitor.terminate()

    @unittest.skipUnless(sys.platform.startswith("linux"), "uses /proc to identify the inventory reader")
    def test_leaving_reset_reaps_slow_reader_and_releases_home(self):
        import hashlib
        import socket
        # A loopback proxy accepts TCP connections but never answers CONNECT.
        try:
            proxy = socket.create_server(("127.0.0.1", 0))
        except PermissionError as error:
            self.skipTest(f"cannot open a loopback test socket: {error}")
        with proxy:
            self.env["HTTPS_PROXY"] = f"http://127.0.0.1:{proxy.getsockname()[1]}"
            lease_name = hashlib.sha256(os.fsencode(self.second)).hexdigest() + ".lock"
            lease = self.registry / "locks" / lease_name
            with self.screen(width=92, height=34) as t:
                t.open_picker("Reset...")
                t.click("slot-2")
                t.wait("Automatic reset settings...")
                pid = os.tcgetpgrp(t.master)
                children = Path(f"/proc/{pid}/task/{pid}/children")
                deadline = time.monotonic() + 4
                reader = None
                while reader is None and time.monotonic() < deadline:
                    for child in children.read_text().split():
                        process = Path("/proc") / child
                        try:
                            if b"read-inventory" not in (process / "cmdline").read_bytes().split(b"\0"):
                                continue
                            lease_fd = next((fd for fd in (process / "fd").iterdir() if fd.readlink() == lease), None)
                            if lease_fd and "lock:" in (process / "fdinfo" / lease_fd.name).read_text():
                                reader = process
                                break
                        except FileNotFoundError:
                            pass  # The child or an individual descriptor may have closed.
                    if reader is None:
                        time.sleep(0.02)
                self.assertIsNotNone(reader, t.frame_containing())
                with lease.open("rb") as lock:
                    exclusive = fcntl.LOCK_EX | fcntl.LOCK_NB
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(lock, exclusive)
                    t.send(b"\x1b")
                    t.wait("Reset · choose an account", timeout=3)
                    self.assertFalse(reader.exists(), "Reset inventory reader outlived its page")
                    fcntl.flock(lock, exclusive)
                t.send(b"q")
            self.assertEqual(self.exitcode, 0)

    def test_reset_page_in_saved_snapshot_is_read_only(self):
        from datetime import datetime
        from zoneinfo import ZoneInfo
        from demo_workflows import demo_usage
        accounts = json.loads(self.saved.read_text())["accounts"]
        report = demo_usage(accounts)
        for row, account in zip(report["accounts"], accounts):
            row.update(account["identity"])
        first = report["accounts"][0]
        captured = datetime.fromisoformat(first["fetchedAt"].replace("Z", "+00:00"))
        expiry = int(captured.timestamp()) + 3600
        first["usage"]["nextKnownCreditExpiryEpochSeconds"] = expiry
        path = self.registry.parent / "quota-snapshot.json"
        path.write_text(json.dumps(report))
        before = self.saved.read_bytes()
        with self.screen("tui", "--from-json", path, width=82, height=33) as t:
            t.open_picker("Reset...")
            t.click("slot-1")
            t.wait("Saved snapshot · read-only")
            t.wait("Reset credits available   2")
            t.wait("Expires in 1h 0m")
            t.wait(datetime.fromtimestamp(expiry, ZoneInfo("America/Los_Angeles")).strftime("%Y-%m-%d %H:%M %Z"))
            t.wait("Back")
            frame = t.frame_containing()
            self.assertNotIn("Start monitor", frame)
            self.assertNotIn("Use 1 reset credit", frame)
            t.click("Back")
            t.wait("Reset · choose an account")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)
        self.assertEqual(before, self.saved.read_bytes())
        self.assertFalse((self.registry / "reset").exists())

    def test_reset_settings_and_monitor_require_separate_confirmations(self):
        # All requests use the dashboard fixture's closed loopback proxy.
        before = self.saved.read_bytes()
        with self.screen("tui", width=83, height=34) as t:
            t.open_picker("Reset...")
            t.click("slot-2")
            t.wait("Automatic reset settings...")
            t.click("Automatic reset settings...")
            t.click("Mode   Off")
            t.click("Mode   Notify only")
            t.wait("Mode   Auto-redeem")
            t.click("Remaining quota threshold   1%")
            t.wait("Remaining quota threshold   0%")
            t.click("Save settings")
            t.wait("Enable automatic redemption?")
            self.assertEqual(self.saved.read_bytes(), before)
            t.click("Cancel")
            t.wait("Save settings")
            t.click("Save settings")
            t.click("Allow automatic redemption")
            t.wait("Mode   Auto-redeem     Monitor   stopped")
            self.assertEqual(self.saved.read_bytes(), before)
            saved = json.loads((self.registry / "reset-policies.json").read_text())
            self.assertEqual(len(saved), 1)
            self.assertEqual(next(iter(saved.values()))["policy"]["threshold"], 0)
            # Launch from a different account. Its screen must also show slot
            # 2's checks, even when slot 1 has no enabled policy of its own.
            t.click("Back")
            t.wait("Reset · choose an account")
            t.click("slot-1")
            t.click("Start monitor here...")
            t.wait("Start the reset monitor?")
            t.click("Cancel")
            t.wait("Start monitor here...")
            self.assertFalse((self.registry / "reset" / "watch.lock").exists())
            t.click("Start monitor here...")
            t.click("Start monitor")
            t.wait("Monitor   running here")
            t.wait("Monitor last checked")
            t.wait("Slot 2 · Reset check failed")
            t.click("Monitor activity...", within_text=True)
            t.wait("Reset monitor · all configured accounts")
            t.wait("Slot 2 · Reset check failed")
            t.send(b"\x1b")
            t.wait("Stop this page's monitor")
            t.click("Back")
            t.wait("Reset · choose an account")
            # Leaving its owner screen synchronously reaps the monitor.
            t.click("slot-2")
            t.wait("Mode   Auto-redeem     Monitor   stopped")
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_reset_editor_detects_a_concurrent_opt_out(self):
        policy_path = self.registry / "reset-policies.json"
        with self.screen("tui", width=100, height=34) as old, self.screen("tui", width=100, height=34) as new:
            for t in (old, new):
                t.open_picker("Reset...")
                t.click("slot-2")
                t.wait("Mode   Off     Monitor   stopped")
            new.click("Automatic reset settings...")
            new.click("Mode   Off")
            new.click("Mode   Notify only")
            new.click("Save settings")
            new.click("Allow automatic redemption")
            new.wait("Settings saved.")
            old.wait("Mode   Auto-redeem     Monitor   stopped", timeout=8)
            old.click("Automatic reset settings...")
            old.wait("Mode   Auto-redeem")

            new.click("Automatic reset settings...")
            new.click("Mode   Auto-redeem")
            new.click("Save settings")
            new.wait("Mode   Off     Monitor   stopped")
            old.click("Save settings")
            old.wait("Settings changed in another window")
            old.wait("Mode   Off")
            self.assertFalse(json.loads(policy_path.read_text()))
            old.send(b"\x1b")
            old.wait("Mode   Off     Monitor   stopped")
            old.send(b"q")
            new.send(b"q")

    def test_reset_confirmation_ignores_paste_and_drag(self):
        with self.screen("tui", width=92, height=34) as t:
            t.open_picker("Reset...")
            t.click("slot-2")
            t.click("Automatic reset settings...")
            t.click("Mode   Off")
            t.click("Mode   Notify only")
            t.click("Save settings")
            t.wait("Enable automatic redemption?")
            # Even if the affirmative action had focus, plain pasted text
            # and its trailing Enter must return to the settings editor.
            t.send(b"\x1b[Bjjunk\r")
            t.wait("Save settings")
            t.click("Save settings")
            t.wait("Enable automatic redemption?")
            t.send(b"\x1b[B\x1b[200~j\r\x1b[201~\r")
            t.wait("Save settings")
            t.click("Save settings")
            t.wait("Enable automatic redemption?")
            yes_x, yes_y = t.mouse_target("Allow automatic redemption")
            no_x, no_y = t.mouse_target("Cancel")
            # A drag crosses Cancel and returns to the affirmative row.
            # Release must never activate a mouse-down that began a drag.
            t.send((f"\x1b[<0;{yes_x};{yes_y}M\x1b[<32;{no_x};{no_y}M"
                    f"\x1b[<0;{yes_x};{yes_y}m\x1b").encode())
            t.wait("Save settings")
            self.assertFalse((self.registry / "reset-policies.json").exists())
            t.send(b"\x03")
        self.assertEqual(self.exitcode, 0)

    def test_reset_double_click_cannot_enable_auto(self):
        with self.screen("tui", width=80, height=13) as t:
            t.send(b"e")
            t.wait("Reset · choose an account")
            t.send(b"\r")
            t.click("Automatic reset settings...")
            t.click("Mode   Off")
            t.click("Mode   Notify only")
            t.send(b"\x1b[B" * 4)
            t.wait("Save settings")
            x, y = t.mouse_target("Save settings")
            click = f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode()
            # The scrolled Save row and the next screen's affirmative row
            # occupy the same cells at this height.
            t.send(click * 2)
            t.wait("Enable automatic redemption?")
            self.assertEqual(t.mouse_target("Allow automatic redemption"), (x, y))
            t.send(b"\x1b")
            t.wait("Save settings")
            self.assertFalse((self.registry / "reset-policies.json").exists())
            t.send(b"q")
        self.assertEqual(self.exitcode, 0)

    def test_snapshot_refresh_and_account_state(self):
        from demo_workflows import demo_usage
        # Give each member its own workspace for unambiguous v1 usage snapshots.
        registry = json.loads(self.saved.read_text())
        for a in registry["accounts"]:
            a["identity"]["accountId"] = f"demo-{a['number']}"
            auth_path = Path(a["home"]) / "auth.json"
            auth = json.loads(auth_path.read_text())
            auth["tokens"]["account_id"] = a["identity"]["accountId"]
            auth_path.write_text(json.dumps(auth))
            if a["number"] == 1:
                Path(self.env["CODEX_HOME"], "auth.json").write_bytes(auth_path.read_bytes())
        self.saved.write_text(json.dumps(registry))
        report = demo_usage(registry["accounts"])
        for row, account in zip(report["accounts"], registry["accounts"]):
            row.update(account["identity"])
        report["accounts"][1]["usage"]["plan"] = "开发团队"
        path = self.registry.parent / "report.json"
        path.write_text(json.dumps(report))
        with self.screen("tui", "--from-json", path, width=80) as t:
            t.wait("82%")
            t.wait("32%")
            t.wait("开发团队")
            t.wait("saved snapshot")
            t.open_picker("Switch account...")
            t.wait("Switch to which account?")
            t.wait("Back")
            cards = t.frame_containing()
            self.assertNotIn("Switch account...", cards)
            self.assertNotIn("watching all accounts", cards)
            self.assertEqual(cards.count("demo@example.test"), 2)
            self.assertIn("82%", cards)
            # A quota line, not just the header, picks the second account.
            t.click("32% left", within_text=True)
            t.wait(GLOBAL_SWITCH)
            self.assertIn("slot-2", t.frame_containing())
            self.assertNotIn("slot-1", t.frame_containing())
            t.send(b"\x1b")
            t.wait("Switch to which account?")
            t.click("Back")
            t.click("Watch accounts")
            t.wait("watching all accounts")
            t.wait("code_review")
            # Re-read the fixture in place, without leaving the terminal.
            w = report["accounts"][0]["usage"]["windows"][0]
            w.update(remainingPercent=73, usedPercent=27)
            path.write_text(json.dumps(report))
            t.click("R refresh", within_text=True)
            t.wait("73%")
            t.click("Esc back", within_text=True)
            t.wait_focused("Watch accounts")
            t.open_picker("Disable / enable account...")
            t.click("slot-2")
            t.click("Confirm change")
            t.wait("Slot 2 disabled")
            self.assertFalse(json.loads(self.saved.read_text())["accounts"][1]["enabled"])
            t.open_picker("Disable / enable account...")
            t.click("slot-2")
            t.click("Confirm change")
            t.wait("Slot 2 enabled")
            self.assertTrue(json.loads(self.saved.read_text())["accounts"][1]["enabled"])
            t.send(b"q")
        self.assertEqual(self.exitcode, 0, self.output)

    def test_nonterminal(self):
        before = self.saved.read_bytes()
        for args, expected in [((), 2), (("tui",), 1)]:
            result = self.command(*args)
            self.assertEqual(result.returncode, expected, result.stderr)
            self.assertTrue(result.stderr)
            self.assertNotIn(b"\x1b[?1049h", result.stdout + result.stderr)
        self.assertEqual(self.saved.read_bytes(), before)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--terminal-child"]:
        sys.exit(run_terminal_child(sys.argv[2:]))
    BINARY = Path(sys.argv.pop(1)).resolve()
    unittest.main()
