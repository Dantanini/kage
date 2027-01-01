"""Tests for scripts/pr_gate.py — pr.sh 開完 PR 一定跑的審查閘（PR-F）。

設計：memory/designs/kage-night-work-host-abstraction-2026-10-26.md §7。
審查者可設定（cross_vendor／claude[:model]／codex[:model]／local:<model>），
預設跨廠商；作者廠商由 kage 啟動 agent 時寫進 KAGE_AUTHOR_VENDOR。
有 P0／P1 → exit 3 給作者修；退回 5 輪仍不過 → exit 4 交 owner；只有 normal_use 的 P0／P1 會擋。
"""

import importlib.util
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
_PATH = ROOT / "scripts" / "pr_gate.py"
_spec = importlib.util.spec_from_file_location("pr_gate", _PATH)
pr_gate = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pr_gate)


# ── 審查者設定 ─────────────────────────────────────────────────────

@pytest.mark.parametrize("text,expected", [
    ("cross_vendor", ("cross_vendor", None)),
    ("claude", ("claude", None)),
    ("claude:opus", ("claude", "opus")),
    ("codex:gpt-6-astra", ("codex", "gpt-6-astra")),
    ("local:qwen3:14b", ("local", "qwen3:14b")),
    ("  codex  ", ("codex", None)),
])
def test_parse_spec(text, expected):
    assert pr_gate.parse_spec(text) == expected


@pytest.mark.parametrize("bad", ["", "gemini", "local", "local:", "cross_vendor:x", "claude:"])
def test_parse_spec_rejects_unknown(bad):
    with pytest.raises(ValueError):
        pr_gate.parse_spec(bad)


def test_load_spec_defaults_to_cross_vendor(tmp_path):
    cfg = tmp_path / "config.yaml"
    cfg.write_text("agents: []\n", encoding="utf-8")
    assert pr_gate.load_spec(cfg) == "cross_vendor"
    assert pr_gate.load_spec(tmp_path / "missing.yaml") == "cross_vendor"


def test_load_spec_reads_review_reviewer(tmp_path):
    cfg = tmp_path / "config.yaml"
    cfg.write_text("review:\n  reviewer: local:qwen3:14b\n", encoding="utf-8")
    assert pr_gate.load_spec(cfg) == "local:qwen3:14b"


# ── 選審查者 ───────────────────────────────────────────────────────

@pytest.mark.parametrize("author,reviewer", [
    ("claude", "codex"), ("codex", "claude"), ("gemini", "claude"),
])
def test_cross_vendor_uses_author_env(author, reviewer):
    r = pr_gate.choose_reviewer("cross_vendor", author, "")
    assert r["vendor"] == reviewer and r["vendor"] != author
    assert r["model"] is None


def test_author_env_beats_commit_trailer():
    # 環境變數是 kage 程式給的，trailer 是 agent 自己寫的——以程式為準。
    r = pr_gate.choose_reviewer("cross_vendor", "codex", "x\n\nCo-Authored-By: Claude y")
    assert r["vendor"] == "claude"


def test_no_env_falls_back_to_trailer_then_default():
    r = pr_gate.choose_reviewer("cross_vendor", "", "x\n\nCo-Authored-By: Claude Opus")
    assert r["vendor"] == "codex"
    r = pr_gate.choose_reviewer("cross_vendor", None, "plain human commit")
    assert r["vendor"] == pr_gate.DEFAULT_REVIEWER
    assert "預設" in r["why"]


def test_unknown_author_env_is_an_error_not_a_guess():
    with pytest.raises(ValueError):
        pr_gate.choose_reviewer("cross_vendor", "mistral", "")


def test_fixed_spec_ignores_author():
    r = pr_gate.choose_reviewer("claude:opus", "claude", "")
    assert (r["vendor"], r["model"]) == ("claude", "opus")
    r = pr_gate.choose_reviewer("local:qwen3:14b", "codex", "")
    assert (r["vendor"], r["model"]) == ("local", "qwen3:14b")


def test_cross_table_covers_every_kage_vendor():
    # vendor.rs 加了一家，跨廠商表沒補 → 這條紅（Python 這邊的窮盡守衛）。
    src = (ROOT / "src" / "bot" / "vendor.rs").read_text(encoding="utf-8")
    body = src.split("pub fn key(self)", 1)[1].split("\n    }\n", 1)[0]
    keys = set(re.findall(r'Vendor::\w+ => "(\w+)"', body))
    assert keys, "vendor.rs 的 fn key 解析不到"
    assert set(pr_gate.CROSS_REVIEWER) == keys
    for author, reviewer in pr_gate.CROSS_REVIEWER.items():
        assert reviewer != author and reviewer in pr_gate.REVIEWER_COMMANDS


@pytest.mark.parametrize("vendor,model,flag", [
    ("codex", "gpt-6-astra", "-m"), ("claude", "opus", "--model"),
])
def test_reviewer_cmd_passes_model(tmp_path, vendor, model, flag):
    cmd = pr_gate.reviewer_cmd(vendor, model, tmp_path, tmp_path / "o.txt")
    assert cmd[cmd.index(flag) + 1] == model


def test_reviewer_cmd_is_read_only(tmp_path):
    codex = pr_gate.reviewer_cmd("codex", None, tmp_path, tmp_path / "o")
    assert codex[codex.index("-s") + 1] == "read-only"
    claude = pr_gate.reviewer_cmd("claude", None, tmp_path, tmp_path / "o")
    assert claude[claude.index("--allowedTools") + 1] == "Read,Grep,Glob"
    local = pr_gate.reviewer_cmd("local", "qwen3:14b", tmp_path, tmp_path / "o")
    assert local[:3] == ["ollama", "run", "qwen3:14b"]


# ── 解析 ───────────────────────────────────────────────────────────

def test_parse_findings_keeps_severity_and_unknown_is_blocking():
    text = ('{"findings": [{"file": "a.py", "line": 1, "summary": "s", "severity": "P2"},'
            ' {"file": "b.py", "summary": "t", "severity": "whatever"},'
            ' {"file": "c.py", "summary": "u"}]}')
    fs = pr_gate.parse_findings(text)
    assert [f["severity"] for f in fs] == ["P2", "P1", "P1"]


def test_parse_findings_unparseable_is_none():
    assert pr_gate.parse_findings("no json here") is None


# ── 閘門主流程 ─────────────────────────────────────────────────────

PR = {"number": 400, "title": "t", "headRefOid": "a" * 40}


class FakeDeps:
    def __init__(self, review='{"findings": []}', verify='{"verdicts": []}',
                 changed=("src/x.rs",), sha="a" * 40, fail=False):
        self.review, self.verify, self.changed = review, verify, list(changed)
        self.sha, self.fail = sha, fail
        self.asks, self.statuses, self.comments = [], [], []

    dirty = False
    moved_to = None

    def head_sha(self):
        if self.moved_to and len(self.asks) >= 1:
            return self.moved_to
        return self.sha

    def is_dirty(self):
        return self.dirty

    def commit_text(self):
        return ""

    def changed_files(self):
        return self.changed

    def diff(self):
        return "DIFF-MARKER"

    def ask(self, reviewer, prompt):
        self.asks.append((reviewer["vendor"], prompt))
        if self.fail:
            raise RuntimeError("boom")
        return self.review if len(self.asks) == 1 else self.verify

    def set_status(self, sha, state, desc):
        self.statuses.append((sha, state, desc))

    def comment(self, body):
        self.comments.append(body)


def _gate(deps, tmp_path, pr=PR, author="claude", spec="cross_vendor"):
    return pr_gate.run_gate(pr, deps, tmp_path / "reviews", spec, author, "清單")


BLOCK = '{"findings": [{"file": "src/x.rs", "line": 3, "summary": "壞", "severity": "P1"}]}'
CONFIRM = '{"verdicts": [{"index": 0, "verdict": "CONFIRMED"}]}'


def test_clean_review_passes(tmp_path):
    d = FakeDeps()
    assert _gate(d, tmp_path) == 0
    assert d.statuses[0][1] == "pending"
    assert d.statuses[-1][:2] == ("a" * 40, "success")
    assert d.asks[0][0] == "codex"
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert rec["passed"] is True and rec["sha"] == "a" * 40
    assert d.comments, "每一輪都要留 PR 留言"


def test_blocking_finding_sends_back_to_author(tmp_path):
    d = FakeDeps(review=BLOCK, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    assert d.statuses[-1][1] == "failure"
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert rec["passed"] is False and pr_gate.blocked_rounds(rec) == 1
    assert "壞" in d.comments[-1]


def _round(tmp_path, n, review=BLOCK, verify=CONFIRM):
    sha = chr(ord("a") + n) * 40
    d = FakeDeps(review=review, verify=verify, sha=sha)
    return d, _gate(d, tmp_path, pr={**PR, "headRefOid": sha})


def test_fifth_rejection_goes_to_owner_third_and_fourth_do_not(tmp_path):
    codes = []
    for n in range(5):
        d, code = _round(tmp_path, n)
        codes.append(code)
    assert codes == [pr_gate.EXIT_FIX] * 4 + [pr_gate.EXIT_OWNER]
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert rec["needs_owner"] is True
    assert d.statuses[-1][1] == "failure"
    assert "退回滿 5 輪" in d.comments[-1]
    # 第六輪仍擋住，不再叫模型。
    d6 = FakeDeps(sha="f" * 40)
    assert _gate(d6, tmp_path, pr={**PR, "headRefOid": "f" * 40}) == pr_gate.EXIT_OWNER
    assert d6.asks == []


def test_old_three_round_hold_is_reviewed_again(tmp_path):
    # 3 輪上限時代存下 needs_owner=True 的紀錄：現在上限 5，要能再審（不看舊旗標）。
    rec = {"pr": 400, "needs_owner": True, "passed": False, "sha": "c" * 40,
           "rounds": [{"sha": s * 40, "status": "blocked", "blocking": []}
                      for s in ("a", "b", "c")]}
    pr_gate.save_record(tmp_path / "reviews", rec)
    d = FakeDeps(sha="d" * 40)
    assert _gate(d, tmp_path, pr={**PR, "headRefOid": "d" * 40}) == pr_gate.EXIT_OK
    assert len(d.asks) == 1, "舊紀錄 3 輪＋needs_owner=True 必須再叫模型"
    saved = pr_gate.load_record(tmp_path / "reviews", 400)
    assert saved["needs_owner"] is False and pr_gate.blocked_rounds(saved) == 3


@pytest.mark.parametrize("trigger", ["manual_edit", "rare_race", "pre_existing", "test_only"])
def test_p1_with_non_normal_trigger_does_not_block(tmp_path, trigger):
    review = ('{"findings": [{"file": "src/x.rs", "line": 3, "summary": "壞", '
              f'"severity": "P1", "trigger": "{trigger}"}}]}}')
    d = FakeDeps(review=review, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_OK
    assert d.statuses[-1][1] == "success"
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert rec["passed"] is True and pr_gate.blocked_rounds(rec) == 0
    assert "壞" in d.comments[-1] and "不擋" in d.comments[-1]
    assert pr_gate.TRIGGER_WHY[trigger] in d.comments[-1]


def test_p1_normal_use_confirmed_blocks(tmp_path):
    review = ('{"findings": [{"file": "src/x.rs", "line": 3, "summary": "壞", '
              '"severity": "P1", "trigger": "normal_use"}]}')
    d = FakeDeps(review=review, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    assert d.statuses[-1][1] == "failure"


def test_missing_or_unreadable_trigger_blocks(tmp_path):
    # BLOCK 沒有 trigger 欄
    d = FakeDeps(review=BLOCK, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    fs = pr_gate.parse_findings(
        '{"findings": [{"file": "a", "summary": "s", "severity": "P1", "trigger": "whatever"}]}')
    assert fs[0]["trigger"] == "normal_use"


def test_p2_normal_use_does_not_block(tmp_path):
    review = ('{"findings": [{"file": "src/x.rs", "line": 3, "summary": "小", '
              '"severity": "P2", "trigger": "normal_use"}]}')
    d = FakeDeps(review=review, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_OK


def test_review_call_site_sends_trigger_values_and_empty_list_is_normal(tmp_path):
    # 斷言在呼叫點：攔 deps.ask 實際收到的第一則提示，不是只測 review_prompt 函式。
    d = FakeDeps()
    assert _gate(d, tmp_path) == 0
    sent = d.asks[0][1]
    for t in ("normal_use", "manual_edit", "rare_race", "pre_existing", "test_only"):
        assert t in sent
    assert "trigger" in sent
    assert "回空清單是正常、預期的結果" in sent
    assert "不要為了有東西可報而找問題" in sent


def test_verify_call_site_checks_trigger_classification(tmp_path):
    d = FakeDeps(review=BLOCK, verify=CONFIRM)
    _gate(d, tmp_path)
    sent = d.asks[1][1]
    assert "trigger" in sent and "分類正確" in sent and "REJECTED" in sent


def test_old_rule_block_on_same_head_is_reviewed_again_and_history_kept(tmp_path):
    # 舊規則（沒有 rules 欄）退回的 head：新規則下要能重審，不能只因同一個 SHA 就維持退回。
    rec = {"pr": 400, "needs_owner": True, "passed": False, "sha": "b" * 40,
           "rounds": [{"sha": s * 40, "status": "blocked", "blocking": []}
                      for s in ("a", "b")]}
    pr_gate.save_record(tmp_path / "reviews", rec)
    same = FakeDeps(sha="b" * 40)
    assert _gate(same, tmp_path, pr={**PR, "headRefOid": "b" * 40}) == pr_gate.EXIT_OK
    assert len(same.asks) == 1
    saved = pr_gate.load_record(tmp_path / "reviews", 400)
    assert len(saved["rounds"]) == 3, "歷史保留"
    assert pr_gate.blocked_rounds(saved) == 1, "被新規則取代的舊退回不再計輪"
    assert saved["passed"] and not saved["needs_owner"]


def test_new_rule_block_on_same_head_still_not_reviewed_twice(tmp_path):
    assert _gate(FakeDeps(review=BLOCK, verify=CONFIRM), tmp_path) == pr_gate.EXIT_FIX
    d = FakeDeps(review=BLOCK, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    assert d.asks == []


def test_verify_call_site_shows_verifier_each_trigger(tmp_path):
    review = ('{"findings": [{"file": "src/x.rs", "line": 3, "summary": "壞", '
              '"severity": "P1", "trigger": "rare_race"}]}')
    d = FakeDeps(review=review, verify=CONFIRM)
    _gate(d, tmp_path)
    assert "trigger＝rare_race" in d.asks[1][1]


def test_five_rejections_cannot_be_unlocked_by_stale_false_flag(tmp_path):
    rec = {"pr": 400, "needs_owner": False, "passed": False, "sha": "e" * 40,
           "rounds": [{"sha": s * 40, "status": "blocked", "blocking": []}
                      for s in ("a", "b", "c", "d", "e")]}
    pr_gate.save_record(tmp_path / "reviews", rec)
    d = FakeDeps(sha="f" * 40)
    assert _gate(d, tmp_path, pr={**PR, "headRefOid": "f" * 40}) == pr_gate.EXIT_OWNER
    assert d.asks == []


def test_rerun_same_sha_after_pass_does_not_call_model(tmp_path):
    assert _gate(FakeDeps(), tmp_path) == 0
    d = FakeDeps()
    assert _gate(d, tmp_path) == 0
    assert d.asks == []
    assert d.statuses[-1][1] == "success"


def test_rerun_same_sha_after_block_does_not_count_twice(tmp_path):
    assert _gate(FakeDeps(review=BLOCK, verify=CONFIRM), tmp_path) == pr_gate.EXIT_FIX
    d = FakeDeps(review=BLOCK, verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    assert d.asks == [], "沒有新 commit 就沒有新的一輪"
    assert pr_gate.blocked_rounds(pr_gate.load_record(tmp_path / "reviews", 400)) == 1


def test_model_failure_is_not_a_pass_and_not_a_round(tmp_path):
    d = FakeDeps(fail=True)
    assert _gate(d, tmp_path) == pr_gate.EXIT_ERROR
    assert d.statuses[-1][1] == "error"
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert rec["passed"] is False and pr_gate.blocked_rounds(rec) == 0


def test_unparseable_review_is_an_error(tmp_path):
    d = FakeDeps(review="我覺得都很好")
    assert _gate(d, tmp_path) == pr_gate.EXIT_ERROR


def test_p2_only_passes_but_is_reported(tmp_path):
    p2 = '{"findings": [{"file": "src/x.rs", "line": 3, "summary": "小事", "severity": "P2"}]}'
    d = FakeDeps(review=p2, verify=CONFIRM)
    assert _gate(d, tmp_path) == 0
    assert "小事" in d.comments[-1]


def test_rejected_by_verify_passes(tmp_path):
    d = FakeDeps(review=BLOCK, verify='{"verdicts": [{"index": 0, "verdict": "REJECTED"}]}')
    assert _gate(d, tmp_path) == 0


def test_finding_outside_diff_is_dropped(tmp_path):
    d = FakeDeps(review=BLOCK.replace("src/x.rs", "src/other.rs"), verify=CONFIRM)
    assert _gate(d, tmp_path) == 0


def test_local_head_must_match_pr_head(tmp_path):
    d = FakeDeps(sha="f" * 40)
    assert _gate(d, tmp_path) == pr_gate.EXIT_USAGE
    assert d.asks == []


def test_fixed_reviewer_is_used(tmp_path):
    d = FakeDeps()
    assert _gate(d, tmp_path, spec="claude:opus", author="claude") == 0
    assert d.asks[0][0] == "claude"


# ── 呼叫點：pr.sh 一定要跑閘門 ───────────────────────────────────────

def _code_lines(path: Path) -> str:
    return "\n".join(l for l in path.read_text(encoding="utf-8").splitlines()
                     if not l.lstrip().startswith("#"))


def test_pr_sh_runs_the_gate_after_opening():
    code = _code_lines(ROOT / "scripts" / "pr.sh")
    gate = "pr_" + "gate.py"
    assert gate in code, "pr.sh 沒有呼叫審查閘"
    # 舊寫法 exec gh pr create 會讓 shell 在開 PR 後就結束，閘門永遠跑不到。
    assert not re.search(r"^\s*exec\s+gh\s+pr\s+create", code, re.M)
    # 閘門的離開碼要成為 pr.sh 的離開碼（不能 || true 吞掉）。
    calls = [l for l in code.splitlines() if re.match(r"\s*python3\s+\S*" + re.escape(gate), l)]
    assert len(calls) == 1, f"pr.sh 該剛好呼叫一次閘門：{calls}"
    assert "||" not in calls[0] and not calls[0].rstrip().endswith("&")
    # 而且在開 PR 之後。
    assert code.index(calls[0]) > code.index("gh pr create --base develop \"${GH_ARGS[@]}\"")


def test_pr_sh_dry_run_mentions_gate():
    import subprocess
    r = subprocess.run(["bash", str(ROOT / "scripts" / "pr.sh"), "--dry-run", "--branch", "feat/x"],
                       capture_output=True, text=True)
    assert r.returncode == 0, r.stderr
    assert "pr_gate.py" in r.stdout


def test_author_env_name_matches_rust():
    src = (ROOT / "src" / "bot" / "vendor.rs").read_text(encoding="utf-8")
    m = re.search(r'pub const AUTHOR_ENV: &str = "(\w+)";', src)
    assert m and m.group(1) == pr_gate.AUTHOR_ENV


def test_missing_verdict_is_an_error_not_a_rejection(tmp_path):
    # 驗證模型漏判某條＝那條沒驗證，不能當成否決放行（#347 自審 P1）。
    d = FakeDeps(review=BLOCK, verify='{"verdicts": []}')
    assert _gate(d, tmp_path) == pr_gate.EXIT_ERROR
    assert d.statuses[-1][1] == "error"


def test_verify_prompt_carries_the_diff(tmp_path):
    # local 審查者不能翻檔；驗證輪沒附 diff 就只能瞎猜（#347 自審 P1）。
    d = FakeDeps(review=BLOCK, verify=CONFIRM)
    _gate(d, tmp_path)
    assert "DIFF-MARKER" in d.asks[1][1]


def test_parse_verdicts_strict():
    assert pr_gate.parse_verdicts('{"verdicts": [{"index": 0, "verdict": "CONFIRMED"},'
                                  ' {"index": 1, "verdict": "rejected"}]}', 2) == [True, False]
    assert pr_gate.parse_verdicts('{"verdicts": [{"index": 0, "verdict": "CONFIRMED"}]}', 2) is None
    assert pr_gate.parse_verdicts('{"verdicts": [{"index": 0, "verdict": "maybe"}]}', 1) is None
    assert pr_gate.parse_verdicts("nope", 1) is None


def test_malformed_finding_is_an_error_not_a_pass(tmp_path):
    # 缺 summary 的 finding 以前被安靜丟掉 → 空清單 → 通過（#347 第 2 輪 P1）。
    bad = '{"findings": [{"file": "src/x.rs", "severity": "P1", "description": "壞"}]}'
    assert pr_gate.parse_findings(bad) is None
    d = FakeDeps(review=bad)
    assert _gate(d, tmp_path) == pr_gate.EXIT_ERROR


def test_dirty_worktree_is_refused(tmp_path):
    # 模型讀的是工作目錄；有未 commit 的改動，審到的就不是那個 SHA（#347 第 2 輪 P1）。
    d = FakeDeps()
    d.dirty = True
    assert _gate(d, tmp_path) == pr_gate.EXIT_USAGE
    assert d.asks == []


def test_head_moving_during_review_is_an_error(tmp_path):
    d = FakeDeps()
    d.moved_to = "e" * 40
    assert _gate(d, tmp_path) == pr_gate.EXIT_ERROR
    assert pr_gate.load_record(tmp_path / "reviews", 400)["passed"] is False


def test_pr_sh_refuses_existing_pr_on_another_base():
    code = _code_lines(ROOT / "scripts" / "pr.sh")
    assert "baseRefName" in code and '!= "develop"' in code


def test_main_checks_base_and_refreshes_develop():
    # 原始碼斷言（main 要打 gh，不好跑）：base 不是 develop 就不審；審前一定 fetch。
    src = _PATH.read_text(encoding="utf-8").split("def main(", 1)[1]
    assert 'pr.get("baseRefName") != BASE' in src
    assert '["git", "fetch", "-q", "origin", BASE]' in src
    assert src.index("baseRefName") < src.index("run_gate(")


def _label(trig):
    return ('{"findings": [{"file": "src/x.rs", "line": 3, "summary": "壞", '
            f'"severity": "P1", "trigger": "{trig}"}}]}}')


def test_verifier_can_correct_under_labeled_trigger_so_real_bug_still_blocks(tmp_path):
    verify = '{"verdicts": [{"index": 0, "verdict": "CONFIRMED", "trigger": "normal_use"}]}'
    d = FakeDeps(review=_label("rare_race"), verify=verify)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    assert "normal_use" in d.comments[-1]


def test_verifier_can_correct_over_labeled_trigger_so_it_does_not_block(tmp_path):
    verify = '{"verdicts": [{"index": 0, "verdict": "CONFIRMED", "trigger": "manual_edit"}]}'
    d = FakeDeps(review=_label("normal_use"), verify=verify)
    assert _gate(d, tmp_path) == pr_gate.EXIT_OK
    assert pr_gate.TRIGGER_WHY["manual_edit"] in d.comments[-1]


def test_verify_prompt_tells_verifier_to_correct_trigger_not_reject(tmp_path):
    d = FakeDeps(review=_label("rare_race"), verify=CONFIRM)
    _gate(d, tmp_path)
    assert '"trigger"' in d.asks[1][1] and "更正" in d.asks[1][1]


def test_trigger_correction_only_from_valid_confirmed_verdict(tmp_path):
    verify = ('{"verdicts": [{"index": 0, "verdict": "CONFIRMED"},'
              ' {"index": 0, "verdict": "REJETCED", "trigger": "rare_race"}]}')
    d = FakeDeps(review=_label("normal_use"), verify=verify)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX


# ── 故意的設計旁要寫理由 ───────────────────────────────────────────

def _missing_reason(severity="P1", trigger="normal_use"):
    return ('{"file": "src/x.rs", "line": 3, "summary": "'
            + pr_gate.pr_review.MISSING_REASON + '：忙的時候整段略過，沒寫為什麼", '
            f'"scenario": "會被當成漏做", "severity": "{severity}", "trigger": "{trigger}"}}')


def test_review_and_verify_call_sites_carry_the_deliberate_behaviour_rule(tmp_path):
    d = FakeDeps(review='{"findings": [' + _missing_reason() + ']}', verify=CONFIRM)
    _gate(d, tmp_path)
    review, verify = d.asks[0][1], d.asks[1][1]
    assert "把理由當成前提" in review
    assert f"「{pr_gate.pr_review.MISSING_REASON}：」" in review
    assert pr_gate.pr_review.MISSING_REASON in verify


def test_a_missing_reason_is_listed_but_never_sends_the_pr_back(tmp_path):
    # 缺註解不是「平常使用會出錯」：模型就算標成 P1／normal_use，擋不擋仍由程式決定。
    d = FakeDeps(review='{"findings": [' + _missing_reason() + ']}', verify=CONFIRM)
    assert _gate(d, tmp_path) == pr_gate.EXIT_OK
    assert d.statuses[-1][1] == "success"
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert rec["passed"] is True and pr_gate.blocked_rounds(rec) == 0
    said = d.comments[-1]
    assert "沒寫為什麼" in said and "不擋" in said
    assert pr_gate.MISSING_REASON_WHY in said


def test_a_real_problem_next_to_a_missing_reason_still_blocks(tmp_path):
    real = ('{"file": "src/x.rs", "line": 9, "summary": "壞", '
            '"severity": "P1", "trigger": "normal_use"}')
    verify = ('{"verdicts": [{"index": 0, "verdict": "CONFIRMED"},'
              ' {"index": 1, "verdict": "CONFIRMED"}]}')
    d = FakeDeps(review='{"findings": [' + _missing_reason() + ', ' + real + ']}', verify=verify)
    assert _gate(d, tmp_path) == pr_gate.EXIT_FIX
    rec = pr_gate.load_record(tmp_path / "reviews", 400)
    assert [f["summary"] for f in rec["rounds"][-1]["blocking"]] == ["壞"]


def test_only_a_summary_that_starts_with_the_label_counts_as_a_missing_reason():
    label = pr_gate.pr_review.MISSING_REASON
    f = {"file": "a", "summary": f"  {label}：x", "severity": "P1", "trigger": "normal_use"}
    assert not pr_gate.is_blocking(f)
    f = {"file": "a", "summary": f"漏接呼叫點（不是{label}）", "severity": "P1", "trigger": "normal_use"}
    assert pr_gate.is_blocking(f)
