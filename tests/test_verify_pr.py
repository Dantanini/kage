"""scripts/verify_pr.sh — the work list's "is this item really done" check.

kage runs it after the model says it is finished (src/cron/worklist.rs); exit
0 = done, and the PR number is read from the JSON on the last stdout line.
Every check is driven by fakes on PATH (cargo, gh, python) inside a throwaway
git repo, so each failure path is exercised without building kage.
"""

import importlib.util
import json
import os
import stat
import subprocess
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).parent.parent
SCRIPT = ROOT / "scripts" / "verify_pr.sh"


def exe(path, body):
    path.write_text("#!/bin/bash\n" + body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IEXEC)


@pytest.fixture
def world(tmp_path):
    wt = tmp_path / "wt"
    (wt / "scripts").mkdir(parents=True)
    subprocess.run(["git", "init", "-q", "-b", "feat/x"], cwd=wt, check=True)
    exe(wt / "scripts" / "check_version_bump.sh", 'exit "${FAKE_GATE_EXIT:-0}"\n')
    git = ["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]
    (wt / "src").mkdir()
    (wt / "src" / "a.rs").write_text("fn a() {}\n")
    (wt / "notes.md").write_text("x\n")
    subprocess.run(git + ["add", "-A"], cwd=wt, check=True)
    subprocess.run(git + ["commit", "-qm", "base"], cwd=wt, check=True)
    subprocess.run(["git", "tag", "base"], cwd=wt, check=True)
    (wt / "src" / "a.rs").write_text("fn a() { b() }\n")
    subprocess.run(git + ["commit", "-qam", "change"], cwd=wt, check=True)
    target = tmp_path / "target"
    (target / "release").mkdir(parents=True)
    binary = target / "release" / "kage"
    binary.write_text("bin")
    os.utime(binary, (1_000_000, 1_000_000))
    bindir = tmp_path / "bin"
    bindir.mkdir()
    exe(
        bindir / "cargo",
        'echo "cargo $*" >> "$FAKE_CALLS"\n'
        'held=free; flock -n "$KAGE_HEAVY_LOCK" true 2>/dev/null || held=held\n'
        'echo "cargo-env JOBS=${CARGO_BUILD_JOBS:-} LOCK=$held" >> "$FAKE_CALLS"\n'
        'tag=untagged; [ -f "$CARGO_TARGET_DIR/CACHEDIR.TAG" ] && tag=tagged\n'
        'echo "tag-env $1 $2 $tag $CARGO_TARGET_DIR" >> "$FAKE_CALLS"\n'
        'echo "profile-env $1 TEST_DEBUG=${CARGO_PROFILE_TEST_DEBUG-unset} RELEASE_DEBUG=${CARGO_PROFILE_RELEASE_DEBUG-unset}" >> "$FAKE_CALLS"\n'
        # 真的 cargo 編本 crate 時印「Compiling kage vX (<這份 checkout>)」到 stderr；
        # FAKE_COMPILE_DIR 假裝編的是別棵樹，FAKE_NO_COMPILE 假裝 cargo 判 fresh 什麼都沒編
        'if [ "$1" = test ]; then\n'
        '  echo "test-saw-mtime $(stat -c %Y src/a.rs) $(stat -c %Y src/sub/b.rs 2>/dev/null)" >> "$FAKE_CALLS"\n'
        '  [ -z "${FAKE_NO_COMPILE:-}" ] && echo "   Compiling kage v0.0.1 (${FAKE_COMPILE_DIR:-$(pwd -P)})" >&2\n'
        'fi\n'
        'case "$1 $2" in\n'
        '  "test ") echo "test result: ok. 5 passed; 0 failed"; echo "test result: ok. 7 passed; 0 failed"; exit "${FAKE_TEST_EXIT:-0}";;\n'
        '  "build --release") echo "release-env CARGO_TARGET_DIR=$CARGO_TARGET_DIR" >> "$FAKE_CALLS"; [ -n "${FAKE_TOUCH_BIN:-}" ] && touch "$FAKE_SHARED_BIN"; exit 0;;\n'
        '  "check --release") echo "check-env CARGO_TARGET_DIR=$CARGO_TARGET_DIR" >> "$FAKE_CALLS"; exit "${FAKE_CHECK_EXIT:-0}";;\n'
        "esac\n"
        # fake cargo-mutants: write mutants.out/*.txt like the real one, under --output
        'if [ "$1" = mutants ]; then\n'
        '  echo "mutants-env CARGO_TARGET_DIR=$CARGO_TARGET_DIR" >> "$FAKE_CALLS"\n'
        '  out=.; diff=; prev=\n'
        '  for a in "$@"; do\n'
        '    if [ "$prev" = --output ]; then out="$a"; fi\n'
        '    if [ "$prev" = --in-diff ]; then diff="$a"; fi\n'
        '    prev="$a"\n'
        '  done\n'
        '  if [ -n "$diff" ]; then cp "$diff" "$FAKE_CALLS.diff"; fi\n'
        '  for a in "$@"; do if [ "$a" = --list ]; then\n'
        '    for i in $(seq 1 ${FAKE_LIST_COUNT:-3}); do echo "src/a.rs:1:1: replace m$i"; done; exit 0; fi; done\n'
        '  if [ -n "${FAKE_LEAVE_TMP:-}" ]; then mkdir -p "$TMPDIR/cargo-mutants-kage-new.tmp"; fi\n'
        '  if [ -n "${FAKE_FILL_TARGET:-}" ]; then mkdir -p "$CARGO_TARGET_DIR"; head -c 100 /dev/zero > "$CARGO_TARGET_DIR/blob"; fi\n'
        '  mkdir -p "$out/mutants.out"\n'
        '  for k in caught missed unviable timeout; do : > "$out/mutants.out/$k.txt"; done\n'
        '  for i in $(seq 1 ${FAKE_CAUGHT:-3}); do echo "src/a.rs:1:1: replace a$i" >> "$out/mutants.out/caught.txt"; done\n'
        '  for i in $(seq 1 ${FAKE_MISSED:-0}); do echo "src/a.rs:1:1: replace missed$i" >> "$out/mutants.out/missed.txt"; done\n'
        '  if [ -n "${FAKE_MUTANTS_SLEEP:-}" ]; then sleep "$FAKE_MUTANTS_SLEEP"; fi\n'
        '  if [ "${FAKE_MISSED:-0}" -gt 0 ]; then exit 2; fi\n'
        '  exit "${FAKE_MUTANTS_EXIT:-0}"\n'
        'fi\n'
        'case "$1" in test) echo "test result: ok. 5 passed; 0 failed"; echo "test result: ok. 7 passed; 0 failed"; exit "${FAKE_TEST_EXIT:-0}";; esac\n'
        "exit 0\n",
    )
    # isolation wrappers: log, strip their own options, run the rest
    exe(
        bindir / "systemd-run",
        'echo "systemd-run $* XDG=${XDG_RUNTIME_DIR:-}" >> "$FAKE_CALLS"\n'
        'if [ -n "${FAKE_NO_SCOPE:-}" ]; then echo "Failed to connect to bus: No medium found" >&2; exit 1; fi\n'
        'while [ $# -gt 0 ]; do case "$1" in -p) shift 2;; --) shift; break;; -*) shift;; *) break;; esac; done\n'
        'exec "$@"\n',
    )
    exe(bindir / "nice", 'echo "nice $*" >> "$FAKE_CALLS"\nshift 2\nexec "$@"\n')
    exe(bindir / "ionice", 'echo "ionice $*" >> "$FAKE_CALLS"\nshift 1\nexec "$@"\n')
    exe(bindir / "gh", 'if [ -n "${FAKE_NO_PR:-}" ]; then exit 1; fi\necho 330\n')
    exe(bindir / "fakepy", 'echo "560 passed in 3.2s"; exit "${FAKE_PYTEST_EXIT:-0}"\n')
    calls = tmp_path / "calls.log"
    psi = tmp_path / "psi"
    psi.write_text("some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=1\n")
    env = {
        "PATH": f"{bindir}:/usr/bin:/bin",
        "HOME": str(tmp_path),
        "CARGO_TARGET_DIR": str(target),
        "KAGE_VERIFY_PYTHON": str(bindir / "fakepy"),
        "FAKE_CALLS": str(calls),
        "TMPDIR": str(tmp_path),
        "KAGE_MUTANTS_TARGET_DIR": str(tmp_path / "target-mutants"),
        "FAKE_SHARED_BIN": str(binary),
        "KAGE_HEAVY_LOCK": str(tmp_path / "heavy.lock"),
        "KAGE_PSI_FILES": str(psi),
    }
    return wt, env, calls


def run(world, **extra):
    wt, env, _ = world
    p = subprocess.run(
        ["bash", str(SCRIPT), str(wt), "base"],
        env={**env, **extra},
        capture_output=True,
        text=True,
    )
    last = p.stdout.strip().splitlines()[-1]
    return p.returncode, json.loads(last), p.stderr


def test_all_green_is_exit_zero_with_counts_and_pr(world):
    code, out, _ = run(world)
    assert code == 0, out
    assert out["ok"] is True
    assert out["cargo_tests"] == 12, "每支 test result 的 passed 要加總"
    assert out["pytest_passed"] == 560
    assert out["pr"] == 330
    assert out["branch"] == "feat/x"
    assert out["binary_unchanged"] is True


def test_never_builds_the_whole_release_binary(world):
    _, _, calls = world
    run(world)
    lines = calls.read_text().splitlines()
    assert "cargo build --release --lib" in lines
    assert "cargo check --release --bin kage" in lines
    assert "cargo build --release" not in lines, "整支 release build 會換掉線上執行檔"


@pytest.mark.parametrize(
    "env,field",
    [
        ({"FAKE_TEST_EXIT": "101"}, "cargo_exit"),
        ({"FAKE_PYTEST_EXIT": "1"}, "pytest_exit"),
        ({"FAKE_CHECK_EXIT": "1"}, "check_bin_exit"),
        ({"FAKE_GATE_EXIT": "1"}, "version_gate_exit"),
    ],
)
def test_any_failing_step_fails_the_whole_check(world, env, field):
    code, out, err = run(world, **env)
    assert code == 1
    assert out["ok"] is False
    assert out[field] != 0
    assert "最後 60 行" in err, "失敗的輸出要印出來，工作清單才能丟回給模型"


def test_release_checks_use_their_own_target_not_the_deploy_cache(world, tmp_path):
    """清單 1b（2026-10-25）：worktree 的 release 檢查跟部署共用 target/release
    時，build.rs 的輸出（KAGE_VERSION）會被 worktree 的版號蓋掉，部署沿用——
    18:55 上線的執行檔報 v0.0.178，develop 只到 v0.0.177。"""
    _, env, calls = world
    code, out, _ = run(world)
    assert code == 0, out
    lines = calls.read_text().splitlines()
    rel = [l for l in lines if l.startswith(("release-env", "check-env"))]
    assert len(rel) == 2, lines
    for l in rel:
        d = l.split("=", 1)[1]
        assert d != env["CARGO_TARGET_DIR"], "release 檢查不可用部署的共用 target"
        assert d.endswith("target-worktree"), l
    dbg = [l for l in lines if l.startswith("cargo test")]
    assert dbg, "debug 測試照舊（共用 debug 快取，不影響部署）"


def test_build_rs_is_touched_so_the_version_is_recomputed_here(world):
    """另一個 worktree 剛用共用 target 跑過，這裡的 build.rs 比它舊就不會重跑——
    lib.rs 的編譯期斷言會擋下（紅得莫名其妙）。開跑前碰一下，版號一定由這份算。"""
    wt, _, _ = world
    b = wt / "build.rs"
    b.write_text("fn main() {}\n")
    os.utime(b, (1_000_000, 1_000_000))
    code, out, _ = run(world)
    assert code == 0, out
    assert b.stat().st_mtime > 1_000_000


def test_release_check_target_is_overridable(world, tmp_path):
    _, _, calls = world
    mine = str(tmp_path / "rel")
    code, out, _ = run(world, KAGE_RELEASE_CHECK_TARGET=mine)
    assert code == 0, out
    rel = [l for l in calls.read_text().splitlines() if l.startswith("release-env")]
    assert rel == [f"release-env CARGO_TARGET_DIR={mine}"]


def test_a_changed_release_binary_fails(world):
    code, out, err = run(world, FAKE_TOUCH_BIN="1")
    assert code == 1
    assert out["binary_unchanged"] is False
    assert "mtime 變了" in err


def test_no_open_pr_fails(world):
    code, out, _ = run(world, FAKE_NO_PR="1")
    assert code == 1
    assert out["pr"] is None


def test_bad_usage_exits_2(tmp_path):
    p = subprocess.run(["bash", str(SCRIPT), str(tmp_path / "nope")], capture_output=True, text=True)
    assert p.returncode == 2




def test_mutants_run_on_the_rust_diff_in_their_own_target_dir(world):
    _, env, calls = world
    code, out, _ = run(world)
    assert code == 0, out
    lines = calls.read_text().splitlines()
    m = [l for l in lines if l.startswith("cargo mutants") and "--list" not in l]
    assert len(m) == 1, lines
    assert "--in-diff" in m[0]
    assert "--in-place" not in m[0], "in-place 被砍時原始碼會留在突變狀態"
    diff = Path(str(calls) + ".diff").read_text()
    assert "src/a.rs" in diff and "notes.md" not in diff, "只餵 .rs 的 diff"
    tdir = [l for l in lines if l.startswith("mutants-env")][0]
    assert tdir.endswith("target-mutants"), "突變要用自己的 target，不碰共用 target／線上執行檔"
    assert out["mutants"] == "gate"
    assert out["mutants_status"] == "ran"
    assert out["mutants_caught"] == 3
    assert out["mutants_missed"] == 0
    assert out["mutants_ok"] is True
    _, _, err = run(world)
    assert "caught=3 missed=0 unviable=0 timeout=0" in err, "空的結果檔要算 0，不能印兩次"
    assert "invalid number" not in err


def test_missed_mutants_fail_and_are_listed_for_the_model(world):
    code, out, err = run(world, FAKE_MISSED="2")
    assert code == 1
    assert out["ok"] is False
    assert out["mutants_missed"] == 2
    assert out["mutants_ok"] is False
    assert "replace missed1" in err and "replace missed2" in err, "missed 要列出來丟回給模型補測試"


def test_report_mode_records_missed_but_does_not_fail(world):
    code, out, _ = run(world, FAKE_MISSED="2", KAGE_VERIFY_MUTANTS="report")
    assert code == 0, out
    assert out["ok"] is True
    assert out["mutants_missed"] == 2


def test_off_mode_skips_mutants(world):
    _, _, calls = world
    code, out, _ = run(world, KAGE_VERIFY_MUTANTS="off")
    assert code == 0
    assert out["mutants_status"] == "off"
    assert not any(l.startswith("cargo mutants") for l in calls.read_text().splitlines())


def test_no_rust_change_skips_mutants(world):
    wt, _, calls = world
    git = ["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]
    subprocess.run(["git", "tag", "-f", "base"], cwd=wt, check=True, capture_output=True)
    (wt / "notes.md").write_text("y\n")
    subprocess.run(git + ["commit", "-qam", "docs"], cwd=wt, check=True)
    code, out, _ = run(world)
    assert code == 0
    assert out["mutants_status"] == "no_rust_changes"
    assert not any(l.startswith("cargo mutants") for l in calls.read_text().splitlines())


def test_red_tests_skip_mutants(world):
    _, _, calls = world
    code, out, _ = run(world, FAKE_TEST_EXIT="101")
    assert code == 1
    assert out["mutants_status"] == "skipped_tests_red"
    assert not any(l.startswith("cargo mutants") for l in calls.read_text().splitlines())


def test_budget_stops_mutants_without_failing_by_itself(world):
    code, out, _ = run(world, FAKE_MUTANTS_SLEEP="5", KAGE_VERIFY_MUTANTS_BUDGET="1")
    assert out["mutants_status"] == "budget"
    assert out["mutants_ok"] is True
    assert code == 0, out


def test_baseline_failure_fails_the_gate(world):
    code, out, _ = run(world, FAKE_MUTANTS_EXIT="4")
    assert code == 1
    assert out["mutants_status"] == "baseline_failed"
    assert out["mutants_ok"] is False


# Mutation isolation and concurrency limits


def mutants_line(calls):
    """The single line that actually starts the mutation run (not the --list count)."""
    lines = calls.read_text().splitlines()
    m = [l for l in lines if l.startswith("cargo mutants") and "--list" not in l]
    assert len(m) == 1, lines
    return lines, m[0]


def test_mutants_never_go_into_the_desktop_users_systemd(world):
    """Use the service cgroup for mutation tests."""
    _, env, calls = world
    code, out, _ = run(world, XDG_RUNTIME_DIR=f"/run/user/{os.getuid()}")
    assert code == 0, out
    lines, m = mutants_line(calls)
    assert not [l for l in lines if l.startswith("systemd-run")], "不准碰 systemd-run（連試跑都不行）"
    i = lines.index(m)
    assert any(l.startswith("nice -n 19 ionice -c3") and "cargo mutants" in l for l in lines[:i])
    assert " -j 1" in m or "--jobs 1" in m
    assert out["mutants_isolation"] == "nice"


def test_scope_isolation_cannot_be_turned_back_on(world):
    _, _, calls = world
    _, out, _ = run(world, KAGE_MUTANTS_ISOLATION="scope")
    assert not [l for l in calls.read_text().splitlines() if l.startswith("systemd-run")]
    assert out["mutants_isolation"] == "nice"


def test_every_cargo_step_is_niced_and_limited_to_two_jobs(world):
    _, _, calls = world
    code, out, _ = run(world)
    assert code == 0, out
    lines = calls.read_text().splitlines()
    cargo = [l for l in lines if l.startswith("cargo ") and "--list" not in l]
    assert len(cargo) >= 4, lines
    for c in cargo:
        assert any(l.startswith("nice -n 19 ionice -c3 ") and l.endswith(c[len("cargo"):]) for l in lines), \
            f"{c} 沒有包 nice/ionice"
    jobs = [l for l in lines if l.startswith("cargo-env")]
    assert jobs and all("JOBS=2" in l for l in jobs), jobs


def test_cargo_jobs_can_be_lowered_by_the_caller(world):
    _, _, calls = world
    run(world, CARGO_BUILD_JOBS="1")
    jobs = [l for l in calls.read_text().splitlines() if l.startswith("cargo-env")]
    assert jobs and all("JOBS=1" in l for l in jobs)


def test_the_whole_run_holds_the_heavy_lock(world):
    _, _, calls = world
    code, out, _ = run(world)
    assert code == 0, out
    envs = [l for l in calls.read_text().splitlines() if l.startswith("cargo-env")]
    assert envs and all("LOCK=held" in l for l in envs), envs


def test_the_run_records_itself_as_the_lock_holder(world):
    wt, env, _ = world
    code, out, _ = run(world)
    assert code == 0, out
    record = Path(env["KAGE_HEAVY_LOCK"] + ".holder").read_text().splitlines()
    assert record[2] == str(wt)
    assert record[3] == f"verify_pr.sh {wt} base"[:80]


def test_waits_for_another_heavy_job_and_gives_up_without_building(world):
    import fcntl
    _, env, calls = world
    with open(env["KAGE_HEAVY_LOCK"], "w") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        code, out, err = run(world, KAGE_HEAVY_LOCK_WAIT="1")
    assert code == 1
    assert out["ok"] is False
    assert out["lock"] == "timeout"
    assert not calls.exists() or "cargo" not in calls.read_text(), "沒拿到鎖不准開跑"
    assert "重工作" in err


def _hot(tmp_path):
    hot = tmp_path / "hot"
    hot.write_text("some avg10=35.10 avg60=20.00 avg300=5.00 total=9\nfull avg10=1.00 avg60=0.00 avg300=0.00 total=1\n")
    return f"{tmp_path / 'psi'} {hot}"


def test_high_memory_pressure_waits_before_every_step_then_runs_at_the_cap(world, tmp_path):
    # 5 個步驟（cargo test、pytest、release lib、check bin、版號閘門）各等滿 1 秒
    code, out, err = run(world, KAGE_PSI_FILES=_hot(tmp_path), KAGE_VERIFY_MUTANTS="off",
                         KAGE_PSI_WAIT_MAX="1", KAGE_PSI_POLL="1")
    assert out["psi_waited"] == 5
    assert out["cargo_exit"] == 0, "等滿照跑"
    assert "記憶體壓力" in err


def test_mutants_also_wait_for_memory_pressure(world, tmp_path):
    _, out, _ = run(world, KAGE_PSI_FILES=_hot(tmp_path), KAGE_PSI_WAIT_MAX="1", KAGE_PSI_POLL="1")
    assert out["mutants_status"] == "ran"
    assert out["psi_waited"] == 6


def test_low_pressure_does_not_wait(world):
    _, out, _ = run(world, KAGE_PSI_WAIT_MAX="5", KAGE_PSI_POLL="1")
    assert out["psi_waited"] == 0


@pytest.mark.parametrize("hour", ["7", "12", "18", "23", "0"])
def test_mutants_run_at_any_hour(world, hour):
    _, _, calls = world
    code, out, err = run(world, KAGE_NOW_HOUR=hour, KAGE_MUTANTS_WINDOW="23-7")
    assert code == 0, out
    assert out["mutants_status"] == "ran"
    assert [l for l in calls.read_text().splitlines() if l.startswith("cargo mutants")]
    assert "待夜間" not in err


def test_no_time_window_left_in_the_scripts():
    root = Path(__file__).resolve().parent.parent
    needles = ["deferred_" + "daytime", "heavy_mutants_" + "window", "KAGE_MUTANTS_" + "WINDOW"]
    for rel in ("scripts/verify_pr.sh", "scripts/lib/heavy.sh"):
        text = (root / rel).read_text(encoding="utf-8")
        left = [n for n in needles if n in text]
        assert not left, f"{rel} still gates mutants by time: {left}"


def _inbound(tmp_path, seconds_ago):
    from datetime import datetime, timedelta, timezone
    ts = datetime.now(timezone.utc) - timedelta(seconds=seconds_ago)
    raw = tmp_path / "kd" / "audit" / "raw"
    raw.mkdir(parents=True, exist_ok=True)
    line = json.dumps({"ts": ts.strftime("%Y-%m-%dT%H:%M:%S.%fZ"), "event_type": "inbound", "data": {}})
    (raw / f"{ts:%Y-%m-%d}.jsonl").write_text(line + "\n")
    return tmp_path / "kd"


def test_waits_while_family_is_talking_then_gives_up_at_the_cap(world, tmp_path):
    kd = _inbound(tmp_path, 60)
    code, out, err = run(world, KAGE_DATA_DIR=str(kd), KAGE_VERIFY_YIELD_MAX="2", KAGE_VERIFY_YIELD_POLL="1")
    assert out["mutants_yield"] == "timed_out"
    assert out["mutants_yield_waited"] >= 2
    assert out["mutants_status"] == "ran", "等滿上限後照跑，不因此跳過"
    assert "讓路" in err


def test_an_inflight_turn_also_makes_it_wait(world, tmp_path):
    kd = tmp_path / "kd"
    (kd / "inflight").mkdir(parents=True)
    (kd / "inflight" / "-100-5.json").write_text("{}")
    _, out, _ = run(world, KAGE_DATA_DIR=str(kd), KAGE_VERIFY_YIELD_MAX="1", KAGE_VERIFY_YIELD_POLL="1")
    assert out["mutants_yield"] == "timed_out"


def test_old_inbound_does_not_wait(world, tmp_path):
    kd = _inbound(tmp_path, 20 * 60)
    _, out, _ = run(world, KAGE_DATA_DIR=str(kd), KAGE_VERIFY_YIELD_MAX="5", KAGE_VERIFY_YIELD_POLL="1")
    assert out["mutants_yield"] == "none"
    assert out["mutants_yield_waited"] == 0


def test_large_diffs_run_one_round_robin_shard(world):
    _, _, calls = world
    code, out, err = run(world, FAKE_LIST_COUNT="130")
    _, m = mutants_line(calls)
    assert "--shard 0/3" in m and "--sharding round-robin" in m
    assert out["mutants_total"] == 130
    assert out["mutants_shard"] == "0/3"
    assert "KAGE_VERIFY_MUTANTS_SHARD" in err, "要說怎麼跑其他分片"
    _, out2, _ = run(world, FAKE_LIST_COUNT="130", KAGE_VERIFY_MUTANTS_SHARD="2")
    assert out2["mutants_shard"] == "2/3"


def test_small_diffs_are_not_sharded(world):
    _, _, calls = world
    _, out, _ = run(world, FAKE_LIST_COUNT="60")
    _, m = mutants_line(calls)
    assert "--shard" not in m
    assert out["mutants_total"] == 60
    assert out["mutants_shard"] == ""


def test_this_runs_leftover_scratch_copies_are_removed_but_not_older_ones(world, tmp_path):
    old = tmp_path / "cargo-mutants-other-run.tmp"
    old.mkdir()
    os.utime(old, (1_000_000, 1_000_000))
    run(world, FAKE_LEAVE_TMP="1")
    assert not (tmp_path / "cargo-mutants-kage-new.tmp").exists(), "本次的暫存要清"
    assert old.exists(), "別次（可能還在跑）的不能動"


def test_oversized_mutants_target_is_cleared(world, tmp_path):
    _, out, _ = run(world, FAKE_FILL_TARGET="1", KAGE_MUTANTS_TARGET_MAX_BYTES="10")
    assert out["mutants_target_cleaned"] is True
    assert not (tmp_path / "target-mutants").exists()


def test_mutants_target_under_the_cap_is_kept(world, tmp_path):
    _, out, _ = run(world, FAKE_FILL_TARGET="1")
    assert out["mutants_target_cleaned"] is False
    assert (tmp_path / "target-mutants" / "blob").exists()


def test_never_clears_the_shared_target(world, tmp_path):
    _, env, _ = world
    shared = env["CARGO_TARGET_DIR"]
    _, out, _ = run(world, FAKE_FILL_TARGET="1", KAGE_MUTANTS_TARGET_MAX_BYTES="10",
                    KAGE_MUTANTS_TARGET_DIR=shared)
    assert out["mutants_target_cleaned"] is False
    assert (Path(shared) / "release" / "kage").exists(), "共用 target 有線上執行檔，絕不能刪"




def test_every_src_rs_is_touched_before_cargo_test(world):
    """cd 進 worktree 之後、跑 cargo 之前，src 底下每個 .rs（含子資料夾）都要碰過。"""
    wt, _, calls = world
    (wt / "src" / "sub").mkdir()
    for f in [wt / "src" / "a.rs", wt / "src" / "sub" / "b.rs"]:
        if not f.exists():
            f.write_text("fn b() {}\n")
        os.utime(f, (1_000_000, 1_000_000))
    code, out, _ = run(world)
    assert code == 0, out
    seen = [l for l in calls.read_text().splitlines() if l.startswith("test-saw-mtime")]
    assert seen, "fake cargo test 沒被叫到"
    mtimes = [int(x) for x in seen[0].split()[1:]]
    assert len(mtimes) == 2
    assert all(m > 1_000_000 for m in mtimes), f"cargo test 開跑時原始碼還是舊 mtime：{seen[0]}"


def test_compiling_line_from_another_worktree_fails(world, tmp_path):
    code, out, err = run(world, FAKE_COMPILE_DIR=str(tmp_path / "other-worktree"))
    assert code == 1
    assert out["ok"] is False
    assert out["compiled_here"] is False
    assert "Compiling" in err


def test_no_compiling_line_at_all_fails(world):
    """cargo 判 fresh、一行 Compiling 都沒有＝跑的是上一棵樹的執行檔。"""
    code, out, _ = run(world, FAKE_NO_COMPILE="1")
    assert code == 1
    assert out["ok"] is False
    assert out["compiled_here"] is False


def test_compiling_line_for_this_worktree_passes(world):
    code, out, _ = run(world)
    assert code == 0, out
    assert out["compiled_here"] is True


@pytest.mark.parametrize("override,expected", [(None, "0"), ("1", "1"), ("2", "2")])
def test_test_debug_default_and_explicit_override(world, override, expected):
    _, _, calls = world
    env = {} if override is None else {"CARGO_PROFILE_TEST_DEBUG": override}
    code, out, _ = run(world, **env)
    assert code == 0, out
    profiles = [line for line in calls.read_text().splitlines()
                if line.startswith("profile-env test ")]
    assert profiles == [f"profile-env test TEST_DEBUG={expected} RELEASE_DEBUG=unset"]


def test_default_test_debug_does_not_change_other_build_profiles(world):
    _, _, calls = world
    code, out, _ = run(world)
    assert code == 0, out
    profiles = [line for line in calls.read_text().splitlines()
                if line.startswith(("profile-env build ", "profile-env check ",
                                    "profile-env mutants "))]
    assert profiles
    assert all("TEST_DEBUG=unset RELEASE_DEBUG=unset" in line for line in profiles)


# ---- 專用 target 的快取標記 ----
# cargo 只在「自己建立」target 時寫 CACHEDIR.TAG。資料夾若先由別的動作建好（例如先複製
# 一份快取進去），cargo 之後永遠不補，夜間清理認不出來就整個保留。

SIGNATURE = "Signature: 8a477f597d28d172789f06886806bc55"
# (環境變數, 資料夾名, 哪一個 cargo 指令會用它)
OWN_TARGETS = [
    ("KAGE_RELEASE_CHECK_TARGET", "rel", "build --release"),
    ("KAGE_RELEASE_CHECK_TARGET", "rel", "check --release"),
    ("KAGE_MUTANTS_TARGET_DIR", "mut", "mutants --in-diff"),
]


def tags_seen(calls, command, target):
    """這個 cargo 指令開跑的當下，target 有沒有標記。"""
    prefix, suffix = f"tag-env {command} ", f" {target}"
    return [l[len(prefix):-len(suffix)] for l in calls.read_text().splitlines()
            if l.startswith(prefix) and l.endswith(suffix)]


@pytest.mark.parametrize("var,name,command", OWN_TARGETS)
def test_own_targets_are_created_with_the_tag_before_cargo_runs(world, tmp_path, var, name, command):
    _, _, calls = world
    target = tmp_path / name
    code, out, _ = run(world, **{var: str(target)})
    assert code == 0, out
    assert tags_seen(calls, command, target) == ["tagged"]
    assert (target / "CACHEDIR.TAG").read_text().splitlines()[0] == SIGNATURE


@pytest.mark.parametrize("marker", [".rustc_info.json", "release/.fingerprint/x", "CACHEDIR.TAG"])
@pytest.mark.parametrize("var,name,command", OWN_TARGETS)
def test_an_existing_untagged_build_dir_gets_the_tag(world, tmp_path, var, name, command, marker):
    """cargo 用過的、先複製快取進來的、上次標記沒寫成只剩空檔的，都要補。"""
    _, _, calls = world
    target = tmp_path / name
    (target / marker).parent.mkdir(parents=True)
    (target / marker).write_text("")
    code, out, _ = run(world, **{var: str(target)})
    assert code == 0, out
    assert tags_seen(calls, command, target) == ["tagged"]
    assert (target / "CACHEDIR.TAG").read_text().splitlines()[0] == SIGNATURE
    assert (target / marker).exists()


@pytest.mark.parametrize("var,name,command", OWN_TARGETS)
def test_a_folder_that_does_not_look_like_cargo_output_is_not_tagged(world, tmp_path, var, name, command):
    """有標記的資料夾會被備份與清理工具當成可丟的，指錯路徑時不能替別人的資料蓋章。"""
    target = tmp_path / name
    target.mkdir()
    (target / "notes.txt").write_text("keep")
    code, out, err = run(world, **{var: str(target)})
    assert code == 0, out
    assert not (target / "CACHEDIR.TAG").exists()
    assert str(target) in err and "CACHEDIR.TAG" in err, "沒標要講出來"


def test_an_existing_tag_is_left_alone(world, tmp_path):
    target, elsewhere = tmp_path / "rel", tmp_path / "elsewhere"
    (target / "release" / ".fingerprint").mkdir(parents=True)
    (target / "CACHEDIR.TAG").write_text("someone else's")
    code, _, _ = run(world, KAGE_RELEASE_CHECK_TARGET=str(target))
    assert code == 0
    assert (target / "CACHEDIR.TAG").read_text() == "someone else's"
    # 斷掉的捷徑：寫進去會在別處長出一個檔
    (target / "CACHEDIR.TAG").unlink()
    (target / "CACHEDIR.TAG").symlink_to(elsewhere)
    code, _, _ = run(world, KAGE_RELEASE_CHECK_TARGET=str(target))
    assert code == 0
    assert not elsewhere.exists()


def test_a_tag_that_cannot_be_written_only_warns(world, tmp_path):
    blocked = tmp_path / "rel"
    blocked.write_text("a file, not a folder")
    code, out, err = run(world, KAGE_RELEASE_CHECK_TARGET=str(blocked))
    assert code == 0, out
    assert str(blocked) in err and "CACHEDIR.TAG" in err


def test_the_nightly_cleanup_accepts_a_target_tagged_here(world, tmp_path):
    """兩邊接起來：沒有標記時清理整個跳過，這支腳本跑過之後就認得。"""
    spec = importlib.util.spec_from_file_location(
        "cleanup_build_cache", ROOT / "scripts" / "cleanup_build_cache.py")
    cleanup = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(cleanup)
    target = tmp_path / "rel"
    deps = target / "debug" / "deps"
    deps.mkdir(parents=True)
    (target / "debug" / ".fingerprint").mkdir()
    for name in cleanup.LOCKS:
        (target / "debug" / name).write_text("")
    (deps / "old.rlib").write_text("x" * 100)

    def plan():
        later = time.time() + cleanup.MIN_AGE + 60
        return cleanup.run_cleanup([target], now=later, probe=lambda: (set(), set()))["entries"]

    # The plan ends with one row about the process scan; it names no directory.
    reasons = [e.get("reason") for e in plan() if "path" in e]
    assert reasons == ["missing or invalid Cargo cache tag"]
    code, out, _ = run(world, KAGE_RELEASE_CHECK_TARGET=str(target))
    assert code == 0, out
    assert sum(e.get("would_remove", 0) for e in plan()) == 1, plan()
    assert (deps / "old.rlib").exists(), "只列計畫，沒有刪"
