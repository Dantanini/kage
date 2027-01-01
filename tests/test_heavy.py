"""Resource-intensive jobs share a lock and respect memory pressure."""

import fcntl
import os
import subprocess
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).parent.parent
HEAVY = ROOT / "scripts" / "heavy.sh"


@pytest.fixture
def env(tmp_path):
    psi = tmp_path / "psi"
    psi.write_text("some avg10=0.00 avg60=0.00 avg300=0.00 total=1\n")
    return {
        "PATH": "/usr/bin:/bin",
        "HOME": str(tmp_path),
        "KAGE_HEAVY_LOCK": str(tmp_path / "heavy.lock"),
        "KAGE_PSI_FILES": str(psi),
    }


def sh(env, *cmd, **extra):
    return subprocess.run(["bash", str(HEAVY), *cmd], env={**env, **extra},
                          capture_output=True, text=True, timeout=60)


def test_runs_the_command_and_passes_its_exit_code(env):
    p = sh(env, "bash", "-c", "echo hi; exit 3")
    assert p.returncode == 3
    assert p.stdout.strip() == "hi"


def test_command_runs_niced_idle_io_two_jobs_under_the_lock(env):
    p = sh(env, "bash", "-c",
           'echo "nice=$(nice) jobs=$CARGO_BUILD_JOBS io=$(ionice -p $$)"; '
           'flock -n "$KAGE_HEAVY_LOCK" true && echo free || echo held')
    assert p.returncode == 0, p.stderr
    out = p.stdout
    assert "nice=19" in out
    assert "jobs=2" in out
    assert "idle" in out
    assert "held" in out.splitlines()[-1]


def test_gives_up_when_another_heavy_job_holds_the_lock(env, tmp_path):
    marker = tmp_path / "ran"
    with open(env["KAGE_HEAVY_LOCK"], "w") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        p = sh(env, "touch", str(marker), KAGE_HEAVY_LOCK_WAIT="1")
    assert p.returncode == 75
    assert not marker.exists(), "沒拿到鎖不准跑"
    assert "重工作" in p.stderr


HOLDER_LINE = "拿鎖的是"
UNKNOWN_LINE = "看不出是誰拿著鎖"


def hold(env, tmp_path, *tail):
    """用真的 heavy.sh 拿住鎖，直到 tmp_path/release 出現。回傳 (Popen, 工作目錄)。"""
    cwd = tmp_path / "job-dir"
    cwd.mkdir()
    ready, release = tmp_path / "ready", tmp_path / "release"
    job = f'touch "{ready}"; while [ ! -e "{release}" ]; do sleep 0.1; done'
    p = subprocess.Popen(["bash", str(HEAVY), "bash", "-c", job, *tail], env=env, cwd=cwd,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.time() + 30
    while not ready.exists():
        assert time.time() < deadline, "拿鎖的那個沒有開跑"
        time.sleep(0.05)
    return p, cwd


def let_go(p, tmp_path):
    (tmp_path / "release").touch()
    try:
        p.wait(timeout=30)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()


def test_waiter_is_told_who_holds_the_lock(env, tmp_path):
    holder, cwd = hold(env, tmp_path, "TAIL-BEYOND-THE-CUT")
    try:
        p = sh(env, "true", KAGE_HEAVY_LOCK_WAIT="1")
    finally:
        let_go(holder, tmp_path)
    assert p.returncode == 75
    line = next((l for l in p.stderr.splitlines() if HOLDER_LINE in l), "")
    assert f"pid {holder.pid}" in line, p.stderr
    assert "heavy.sh bash -c touch" in line, "要看得出它在跑什麼"
    assert str(cwd) in line, "要看得出它在哪個目錄跑"
    assert "開始" in line
    assert "TAIL-BEYOND-THE-CUT" not in p.stderr, "指令只印前面一小段"


def test_waiter_gets_the_lock_after_the_holder_finishes(env, tmp_path):
    holder, _ = hold(env, tmp_path)
    marker, err = tmp_path / "ran", tmp_path / "waiter.err"
    try:
        with open(err, "w") as f:
            waiter = subprocess.Popen(["bash", str(HEAVY), "touch", str(marker)],
                                      env={**env, "KAGE_HEAVY_LOCK_WAIT": "60"},
                                      stdout=subprocess.DEVNULL, stderr=f)
        deadline = time.time() + 30
        while HOLDER_LINE not in err.read_text():
            assert time.time() < deadline, err.read_text()
            time.sleep(0.05)
        assert not marker.exists()
    finally:
        let_go(holder, tmp_path)
    assert waiter.wait(timeout=30) == 0
    assert marker.exists()


def test_long_wait_repeats_who_holds_the_lock(env, tmp_path):
    holder, _ = hold(env, tmp_path)
    try:
        p = sh(env, "true", KAGE_HEAVY_LOCK_WAIT="3", KAGE_HEAVY_LOCK_REPORT="1")
    finally:
        let_go(holder, tmp_path)
    assert p.returncode == 75, "分段等，總時限與離開碼不變"
    lines = [l for l in p.stderr.splitlines() if HOLDER_LINE in l]
    assert len(lines) == 3, p.stderr  # 開始等 1 次＋第 1、2 秒各 1 次
    assert all(f"pid {holder.pid}" in l for l in lines)
    assert "已等 2s" in p.stderr


def test_fractional_wait_still_gives_up_cleanly(env, tmp_path):
    # 不是整數秒的時限不分段，照原樣交給 flock；不准變成算術錯誤或等不完
    marker = tmp_path / "ran"
    with open(env["KAGE_HEAVY_LOCK"], "w") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        p = sh(env, "touch", str(marker), KAGE_HEAVY_LOCK_WAIT="0.5", KAGE_HEAVY_LOCK_REPORT="1")
    assert p.returncode == 75
    assert not marker.exists()
    assert "syntax error" not in p.stderr and "語法錯誤" not in p.stderr, p.stderr


def test_odd_timestamp_in_the_record_cannot_let_the_job_run_without_the_lock(env, tmp_path):
    holder, _ = hold(env, tmp_path)
    record = Path(env["KAGE_HEAVY_LOCK"] + ".holder")
    lines = record.read_text().splitlines()
    lines[1] = "08"  # 會被當成八進位而算術出錯的數字
    record.write_text("\n".join(lines) + "\n")
    marker = tmp_path / "ran"
    try:
        p = sh(env, "touch", str(marker), KAGE_HEAVY_LOCK_WAIT="1")
    finally:
        let_go(holder, tmp_path)
    assert p.returncode == 75, p.stderr
    assert not marker.exists(), "顯示出錯也不准沒拿到鎖就跑"
    assert f"pid {holder.pid}" in p.stderr


def held_by_someone_else(env, record):
    """鎖被別人拿著（不是記錄裡那個程序）時去等，回傳等的那個的結果。"""
    Path(env["KAGE_HEAVY_LOCK"] + ".holder").write_text(record)
    with open(env["KAGE_HEAVY_LOCK"], "w") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        return sh(env, "true", KAGE_HEAVY_LOCK_WAIT="1")


def test_record_of_a_finished_holder_is_not_shown(env):
    gone = subprocess.Popen(["true"])
    gone.wait()
    p = held_by_someone_else(env, f"{gone.pid}\n{int(time.time())}\n/old/dir\nOLD-JOB cargo test\n")
    assert p.returncode == 75
    assert "OLD-JOB" not in p.stderr and "/old/dir" not in p.stderr, "舊記錄不准印出來"
    assert HOLDER_LINE not in p.stderr
    assert UNKNOWN_LINE in p.stderr


def test_record_whose_pid_is_alive_but_not_holding_is_not_shown(env):
    # 記錄裡的 pid 後來被別的程序拿去用：活著，但沒有開著這把鎖
    other = subprocess.Popen(["sleep", "30"])
    try:
        p = held_by_someone_else(env, f"{other.pid}\n{int(time.time())}\n/old/dir\nOLD-JOB cargo test\n")
    finally:
        other.kill()
        other.wait()
    assert p.returncode == 75
    assert "OLD-JOB" not in p.stderr and f"pid {other.pid}" not in p.stderr
    assert UNKNOWN_LINE in p.stderr


def test_garbage_record_is_not_shown(env):
    p = held_by_someone_else(env, "not-a-pid; rm -rf x\n$(id)\n\n")
    assert p.returncode == 75
    assert HOLDER_LINE not in p.stderr
    assert UNKNOWN_LINE in p.stderr


def test_unwritable_record_does_not_break_the_job(env, tmp_path):
    Path(env["KAGE_HEAVY_LOCK"] + ".holder").mkdir()  # 寫不進去也讀不出來
    p = sh(env, "bash", "-c", "echo hi; exit 3")
    assert p.returncode == 3
    assert p.stdout.strip() == "hi"
    assert p.stderr == "", "記錄寫不進去要安靜略過"
    holder, _ = hold(env, tmp_path)
    try:
        w = sh(env, "true", KAGE_HEAVY_LOCK_WAIT="1")
    finally:
        let_go(holder, tmp_path)
    assert w.returncode == 75
    assert UNKNOWN_LINE in w.stderr
    assert "directory" not in w.stderr


def test_nested_call_keeps_the_outer_job_as_the_holder(env, tmp_path):
    p = sh(env, "bash", "-c", f'bash {HEAVY} true; sed -n 4p "$KAGE_HEAVY_LOCK.holder"')
    assert p.returncode == 0, p.stderr
    assert p.stdout.startswith("heavy.sh bash -c"), p.stdout


def test_nested_heavy_call_does_not_deadlock(env):
    # 內層是子行程（不是 exec 接手），外層還拿著鎖——沒有 KAGE_HEAVY_HELD 就會自己等自己
    p = sh(env, "bash", "-c", f'bash {HEAVY} echo inner; echo "rc=$?"', KAGE_HEAVY_LOCK_WAIT="2")
    assert p.returncode == 0, p.stderr
    assert p.stdout.split() == ["inner", "rc=0"]


def test_waits_while_memory_pressure_is_high(env, tmp_path):
    hot = tmp_path / "hot"
    hot.write_text("some avg10=25.00 avg60=1.00 avg300=1.00 total=1\n")
    p = sh(env, "true", KAGE_PSI_FILES=f"{env['KAGE_PSI_FILES']} {hot}",
           KAGE_PSI_WAIT_MAX="2", KAGE_PSI_POLL="1")
    assert p.returncode == 0
    assert "記憶體壓力" in p.stderr


def test_missing_pressure_files_are_ignored(env, tmp_path):
    p = sh(env, "true", KAGE_PSI_FILES=str(tmp_path / "nope"), KAGE_PSI_WAIT_MAX="1")
    assert p.returncode == 0
    assert "記憶體壓力" not in p.stderr


def test_never_uses_systemd_run():
    for f in ["scripts/heavy.sh", "scripts/lib/heavy.sh", "scripts/verify_pr.sh"]:
        code = [l for l in (ROOT / f).read_text().splitlines() if not l.lstrip().startswith("#")]
        assert not [l for l in code if "systemd-run" in l], f"{f} 不准用 systemd-run（會進 user@1000）"


def test_usage_error_without_a_command(env):
    assert sh(env).returncode == 2
