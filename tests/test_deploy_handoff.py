"""scripts/lib/deploy-handoff.sh — /deploy 交棒協定的行為測試。

用假的 systemctl（印出可設定的 MainPID）與暫存的 KAGE_V3_DATA_DIR，
真的跑 shell 函式；另外對 deploy-from-develop.sh 的呼叫點做原始碼守衛。
"""

import os
import re
import stat
import subprocess
import threading
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).parent.parent
LIB = ROOT / "scripts" / "lib" / "deploy-handoff.sh"
DEPLOY = ROOT / "scripts" / "deploy-from-develop.sh"


@pytest.fixture
def env(tmp_path):
    data = tmp_path / "data"
    (data / "restart").mkdir(parents=True)
    stub = tmp_path / "fake-systemctl"
    pidfile = tmp_path / "mainpid"
    pidfile.write_text("4242\n")
    stub.write_text(f'#!/usr/bin/env bash\ncat "{pidfile}"\n')
    stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
    e = {
        "PATH": os.environ["PATH"],
        "HOME": str(tmp_path),
        "KAGE_V3_DATA_DIR": str(data),
        "KAGE_SYSTEMCTL": str(stub),
        "KAGE_DEPLOY_ID": "deploy-1",
    }
    return {"env": e, "dir": data / "restart", "pidfile": pidfile}


def sh(env, body, extra=None):
    e = dict(env["env"])
    e.update(extra or {})
    return subprocess.run(
        ["bash", "-c", f"source {LIB}; {body}"],
        env=e, capture_output=True, text=True, timeout=30,
    )


def register(env, pid="4242"):
    (env["dir"] / "handoff.pid").write_text(pid + "\n")


def test_can_take_over_true_on_match(env):
    register(env)
    assert sh(env, "kage_can_take_over").returncode == 0


def test_can_take_over_false_without_deploy_id(env):
    register(env)
    env["env"].pop("KAGE_DEPLOY_ID")
    assert sh(env, "kage_can_take_over").returncode != 0
    assert sh(env, "kage_can_take_over", {"KAGE_DEPLOY_ID": ""}).returncode != 0


def test_can_take_over_false_without_pid_file(env):
    assert sh(env, "kage_can_take_over").returncode != 0


def test_can_take_over_false_on_pid_mismatch(env):
    register(env, "999")
    assert sh(env, "kage_can_take_over").returncode != 0


def test_can_take_over_false_when_main_pid_zero_or_empty(env):
    register(env, "0")
    env["pidfile"].write_text("0\n")
    assert sh(env, "kage_can_take_over").returncode != 0
    register(env, "")
    env["pidfile"].write_text("\n")
    assert sh(env, "kage_can_take_over").returncode != 0


def test_hand_off_returns_0_when_kage_takes_it(env):
    register(env)
    d = env["dir"]

    def taker():
        for _ in range(100):
            if (d / "build.done").exists():
                snap = (d / "build.done").read_text()
                time.sleep(1)
                (d / "build.done").rename(d / "build.taken")
                (d / "snap").write_text(snap)
                return
            time.sleep(0.05)

    t = threading.Thread(target=taker)
    t.start()
    r = sh(env, "kage_hand_off abc1234", {"KAGE_HANDOFF_WAIT": "5"})
    t.join()
    assert r.returncode == 0, r.stderr
    assert (d / "build.taken").exists() and not (d / "build.done").exists()
    lines = (d / "snap").read_text().splitlines()
    assert lines == ["id=deploy-1", "status=ok", "rev=abc1234", "reason="]


def test_hand_off_times_out_and_expires(env):
    register(env)
    r = sh(env, "kage_hand_off abc1234", {"KAGE_HANDOFF_WAIT": "2"})
    assert r.returncode == 1
    d = env["dir"]
    assert (d / "build.expired").exists()
    assert not (d / "build.done").exists()


def test_report_failure_writes_single_line_reason(env):
    register(env)
    r = sh(env, "kage_report_failure $'cargo\\nbuild\\r失敗'; echo rc=$?")
    assert r.returncode == 0 and "rc=0" in r.stdout
    lines = (env["dir"] / "build.done").read_text().splitlines()
    assert lines[0] == "id=deploy-1"
    assert lines[1] == "status=failed"
    assert lines[2] == "rev="
    assert lines[3] == "reason=cargo build 失敗"
    assert len(lines) == 4


def test_report_failure_silent_when_not_capable(env):
    r = sh(env, "kage_report_failure boom")
    assert r.returncode == 0
    assert not (env["dir"] / "build.done").exists()


def _code(path):
    return "\n".join(
        l for l in path.read_text().splitlines() if not l.lstrip().startswith("#")
    )


def test_call_site_hand_off_sits_between_version_check_and_restart():
    s = _code(DEPLOY)
    check = s.index("check_built_version.sh")
    hand = s.index("kage_hand_off")
    restart = s.index("$KAGE_SYSTEMCTL restart kage")
    assert check < hand < restart
    assert "kage_can_take_over" in s[check:restart]
    assert ". \"$(dirname \"$0\")/lib/deploy-handoff.sh\"" in s


def test_call_site_every_failure_exit_reports():
    s = _code(DEPLOY)
    block = s[s.index("=== deploy start"):]
    exits = len(re.findall(r"\bexit 1\b", block))
    reports = len(re.findall(r"\bkage_report_failure\b", block))
    assert exits >= 5
    assert reports == exits


@pytest.fixture
def notify_function():
    # Never source the rest of the script, which performs an actual deployment.
    return re.search(r"(?ms)^tg_notify\(\) \{.*?^}", DEPLOY.read_text()).group()


@pytest.mark.parametrize("thread", ["", "42"])
@pytest.mark.parametrize("failure", [False, True])
def test_deploy_notify_private_transport(tmp_path, thread, failure, notify_function):
    """Exercise the actual function only, with a local stand-in for curl."""
    import json

    sentinel = "123:sample_value-test"
    (tmp_path / ".env").write_text(f'TELEGRAM_BOT_TOKEN="{sentinel}"\r\n')
    stub = tmp_path / "curl"
    stub.write_text("""#!/usr/bin/env python3
import json, os, sys
with open('capture', 'w') as f:
    json.dump([sys.argv[1:], sys.stdin.read(), list(os.environ.values())], f)
sys.exit(int(os.environ['FAIL']))
""")
    stub.chmod(0o700)
    result = subprocess.run(
        ["bash", "-uc", notify_function + '\ntg_notify "$1"', "notify", "ok & ready\nnext"],
        cwd=tmp_path, input="", capture_output=True, text=True, timeout=5,
        env={"HOME": str(tmp_path), "PATH": f"{tmp_path}:{os.defpath}",
             "KAGE_V3_DATA_DIR": str(tmp_path), "KAGE_DEPLOY_CHAT_ID": "-7",
             "KAGE_DEPLOY_THREAD_ID": thread, "FAIL": "1" if failure else "0"},
    )
    assert result.returncode == 0
    args, config, environ = json.loads((tmp_path / "capture").read_text())
    assert sentinel not in repr([args, environ, result.stdout, result.stderr])
    assert args[0] == "-q" and args[args.index("--config") + 1] == "-"
    assert config.strip() == f'url = "https://api.telegram.org/bot{sentinel}/sendMessage"'
    assert "chat_id=-7" in args and "text=ok & ready\nnext" in args
    assert [x for x in args if x.startswith("message_thread_id=")] == (
        ["message_thread_id=42"] if thread else []
    )


@pytest.mark.parametrize("value", ["", "bad/path", "12:broken value", "12:ok#fragment"])
def test_deploy_skips_invalid_token(tmp_path, value, notify_function):
    (tmp_path / ".env").write_text(f"TELEGRAM_BOT_TOKEN={value}\n")
    result = subprocess.run(
        ["bash", "-uc", notify_function + '\ncurl() { echo called; }\ntg_notify test'],
        cwd=tmp_path, capture_output=True, text=True, timeout=5,
        env={"HOME": str(tmp_path), "KAGE_V3_DATA_DIR": str(tmp_path),
             "KAGE_DEPLOY_CHAT_ID": "-7", "PATH": os.defpath},
    )
    assert result.returncode == 0
    assert "skipped" in result.stdout and "called" not in result.stdout
