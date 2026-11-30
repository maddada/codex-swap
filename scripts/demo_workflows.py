"""Exercise the built xswap CLI offline on Linux/macOS, using a disposable registry."""

import argparse
import base64
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
SESSION = "018e17b0-f69a-7086-9841-a2e48acbe07b"


def credentials(alias):
    payload = {"email": f"{alias}@example.test", "https://api.openai.com/auth": {
        "chatgpt_user_id": f"user-{alias}"}}
    claim = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
    return {"auth_mode": "chatgpt", "tokens": {
        "account_id": f"demo-{alias}", "id_token": f"fixture.{claim}.unsigned",
        "refresh_token": "fixture-only", "access_token": "fixture-only"}}


def demo_usage(accounts):
    fetched = datetime.now(timezone.utc).replace(microsecond=0)

    def timestamp(value):
        return value.isoformat().replace("+00:00", "Z")

    def window(scope, period, remaining, resets_in):
        seconds = {"session": 18000, "weekly": 604800}[period]
        reset = fetched + timedelta(seconds=resets_in)
        return dict(scope=scope, kind=period, usedPercent=100 - remaining,
                    remainingPercent=remaining, windowSeconds=seconds,
                    resetsAt=timestamp(reset), resetsAtEpochSeconds=int(reset.timestamp()),
                    resetAfterSeconds=resets_in, pacing=None)

    windows = [
        [window("codex", "session", 82, 9600), window("codex", "weekly", 64, 223200)],
        [window("codex", "weekly", 32, 100800), window("code_review", "weekly", 0, 223200)],
        [window("codex", "session", 57, 4200), window("codex", "weekly", 91, 417600)],
    ]
    reports = []
    for account, periods, plan, reset_credits in zip(accounts, windows, ("plus", "pro", "team"), (2, 0, 1)):
        alias = account["alias"]
        reports.append(dict(
            number=account["number"], alias=alias, email=f"{alias}@example.test",
            accountId=f"demo-{alias}", userId=f"user-{alias}", fetchedAt=timestamp(fetched),
            usage=dict(plan=plan, allowed=True, limitReached=False, windows=periods,
                       credits=None, resetCreditsAvailable=reset_credits), error=None,
        ))
    return {"schemaVersion": 1, "accounts": reports}


def demo(binary, root, interactive=False):
    main, registry, home, project = [root / name for name in ("main", "registry", "user", "project")]
    for directory in (main, registry, home, project):
        directory.mkdir(mode=0o700)
    nested = project / "subdir"
    nested.mkdir()
    fake = root / "fixture-codex"
    fake.write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
home = Path(os.environ['CODEX_HOME'])
print(json.dumps(dict(home=str(home), account=json.loads((home/'auth.json').read_text())['tokens']['account_id'],
                      args=sys.argv[1:], sqlite=os.getenv('CODEX_SQLITE_HOME'))))
""")
    fake.chmod(0o700)
    env = {"PATH": os.defpath, "HOME": str(home), "CODEX_HOME": str(main),
           "XSWAP_HOME": str(registry), "XSWAP_CODEX_HOME": str(main),
           "XSWAP_STOP_CODEX": "never", "XSWAP_CODEX_BIN": str(fake)}

    def run(*args, code=0, cwd=nested):
        proc = subprocess.run([binary, *args], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=15)
        if proc.returncode != code:
            raise RuntimeError(f"xswap {args[0]}: expected exit {code}, got {proc.returncode}\n{proc.stderr}")
        return proc

    accounts = [{"number": i, "alias": alias, "auth": credentials(alias), "enabled": True,
                 "shareHistory": False} for i, alias in enumerate(("personal", "lab", "work"), 1)]
    original = json.dumps(accounts[0]["auth"])
    (main / "auth.json").write_text(original)
    (main / "auth.json").chmod(0o600)
    (main / "config.toml").write_text('sqlite_home = "shared-state"\n')
    backup = root / "demo-backup.json"
    backup.write_text(json.dumps({"format": "codex-swap-account-backup", "schemaVersion": 1,
                                 "default": 2, "accounts": accounts}))
    backup.chmod(0o600)
    run("import", backup)
    run("map", "work", project)
    if interactive:
        # Keep all identity and quota reads inside the disposable fixture.
        snapshot = root / "usage.json"
        readings = demo_usage(accounts)
        readings["accounts"][2].update(usage=None, error="Access token expired. Run xswap login work.")
        snapshot.write_text(json.dumps(readings))
        env.update(HTTPS_PROXY="http://127.0.0.1:9", HTTP_PROXY="http://127.0.0.1:9")
        if "TERM" in os.environ:
            env["TERM"] = os.environ["TERM"]
        print("Demo accounts: personal, lab, work. Open Switch account to browse account cards, or Watch accounts for quota windows.", flush=True)
        return subprocess.call([binary, "tui", "--from-json", snapshot], env=env, cwd=nested)

    fixture = ROOT / "tests/fixtures/usage-v1.json"
    print(run("usage", "--compact", "--from-json", fixture).stdout.rstrip())
    snapshot = json.loads(fixture.read_text())
    error = dict(snapshot["accounts"][0], number=99, alias="needs-login",
                 usage=None, error="Offline fixture: account login expired")
    snapshot["accounts"].append(error)
    mixed = root / "mixed.json"
    mixed.write_text(json.dumps(snapshot))
    output = run("usage", "--compact", "--from-json", mixed, code=1).stdout
    assert "needs-login" in output and "account login expired" in output
    print("OK  额度快照保留成功账号及独立错误，混合结果退出码为 1")

    status = json.loads(run("status", "--json").stdout)
    assert status["active"]["number"] == 1 and status["launchDefault"] == 2
    assert json.loads(run("resolve", "--json", cwd=root).stdout)["selectedAccount"]["number"] == 2
    chosen = json.loads(run("resolve", "--json").stdout)
    assert chosen["selectedAccount"]["number"] == 3 and chosen["mappedDirectory"] == str(project)
    assert json.loads(run("resolve", "personal", "--json").stdout)["codexHome"] == str(main)
    print("OK  主登录 personal，保存默认 lab，项目子目录解析到 work")

    # Distinct, pre-existing content lets the demo detect clobbering or the wrong history.
    (main / "sessions").mkdir()
    transcript = main / "sessions" / f"rollout-{SESSION}.jsonl"
    transcript.write_text(json.dumps({"type": "session_meta", "payload": {"id": SESSION}}) + "\n")
    index = main / "session_index.jsonl"
    index.write_text(json.dumps({"id": SESSION, "thread_name": "fixture thread"}) + "\n")
    sqlite = main / "shared-state"
    sqlite.mkdir()
    with sqlite3.connect(sqlite / "demo.sqlite") as db:
        db.execute("CREATE TABLE demo_thread (id TEXT)")
        db.execute("INSERT INTO demo_thread VALUES (?)", (SESSION,))
    content = {p: p.read_bytes() for p in (transcript, index, sqlite / "demo.sqlite")}
    for action in ("resume", "fork"):
        child = json.loads(run("run", "--share-history", "--", action, SESSION).stdout)
        assert child["account"] == "demo-work" and child["home"] == chosen["codexHome"]
        assert child["args"][-2:] == [action, SESSION] and child["sqlite"] == str(sqlite)
        assert f'sqlite_home="{sqlite}"' in child["args"] or f"sqlite_home='{sqlite}'" in child["args"]
        for item in ("sessions", "archived_sessions", "session_index.jsonl", "history.jsonl", "thread-writer-locks"):
            assert (Path(child["home"]) / item).samefile(main / item)
    assert all(p.read_bytes() == data for p, data in content.items())
    lab = Path(json.loads(run("resolve", "lab", "--json").stdout)["codexHome"])
    private_file = lab / "history.jsonl"
    private_file.write_text("private transcript\n")
    refused = run("run", "lab", "--share-history", "--", "resume", SESSION, code=1)
    assert "private history" in refused.stderr and not refused.stdout
    assert private_file.read_text() == "private transcript\n" and not (lab / "sessions").exists()
    print("OK  resume / fork 传递同一 UUID，选中 work，索引与 SQLite 目录共享，已有内容完整")
    refused = run("run", "--pick", code=1)
    assert not refused.stdout and refused.stderr.strip()
    assert json.loads(run("status", "--json").stdout) == status and (main / "auth.json").read_text() == original
    print("OK  私有历史冲突和非交互选择均拒绝，主登录及启动默认保持完整")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=Path, default=ROOT / "target/release/xswap")
    parser.add_argument("--ui", action="store_true", help="open the clickable dashboard with disposable accounts")
    args = parser.parse_args()
    if os.name != "posix":
        parser.error("this demo uses a POSIX fake Codex executable")
    with tempfile.TemporaryDirectory(prefix="xswap-demo-") as directory:
        return demo(args.binary.resolve(strict=True), Path(directory).resolve(), args.ui)


if __name__ == "__main__":
    raise SystemExit(main())
