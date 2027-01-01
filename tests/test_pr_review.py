"""Tests for scripts/pr_review.py — 夜間 PR reviewer（異廠商審、驗證過才發）。"""

import importlib.util
import json
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
_PATH = ROOT / "scripts" / "pr_review.py"
_spec = importlib.util.spec_from_file_location("pr_review", _PATH)
pr_review = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pr_review)


# ── 作者廠商 → 審查廠商（窮盡表）─────────────────────────────────────

def test_reviewer_table_is_exhaustive_and_cross_vendor():
    assert set(pr_review.REVIEWER_FOR) == set(pr_review.VENDORS)
    assert set(pr_review.MODEL_COMMANDS) == set(pr_review.VENDORS)
    for author, reviewer in pr_review.REVIEWER_FOR.items():
        assert reviewer != author
        assert reviewer in pr_review.VENDORS


@pytest.mark.parametrize("text,expected", [
    ("fix: x\n\nCo-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>", "claude"),
    ("feat: y\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)", "claude"),
    ("fix: z\n\nCo-authored-by: Codex <codex@openai.com>", "codex"),
    ("fix: z\n\nCo-Authored-By: ChatGPT <noreply@openai.com>", "codex"),
])
def test_detect_author_vendor(text, expected):
    vendor, _why = pr_review.detect_author_vendor(text)
    assert vendor == expected


def test_detect_author_vendor_unknown_and_mixed_are_none():
    assert pr_review.detect_author_vendor("fix: plain human commit")[0] is None
    mixed = "a\n\nCo-Authored-By: Claude x\n\nb\n\nCo-authored-by: Codex y"
    vendor, why = pr_review.detect_author_vendor(mixed)
    assert vendor is None and why


# ── 已審過的 sha 不重審 ─────────────────────────────────────────────

def test_needs_review_by_head_sha():
    pr = {"number": 7, "headRefOid": "abc"}
    assert pr_review.needs_review({}, pr)
    assert not pr_review.needs_review({"7": "abc"}, pr)
    assert pr_review.needs_review({"7": "old"}, pr)


# ── 解析與驗證 ──────────────────────────────────────────────────────

def test_parse_findings_accepts_fenced_json_and_rejects_garbage():
    text = 'blah\n```json\n{"findings":[{"file":"src/a.rs","line":3,"summary":"s","scenario":"x"}]}\n```'
    got = pr_review.parse_findings(text)
    assert got == [{"file": "src/a.rs", "line": 3, "summary": "s", "scenario": "x"}]
    assert pr_review.parse_findings('{"findings": []}') == []
    assert pr_review.parse_findings("I could not review this.") is None
    assert pr_review.parse_findings('{"nope": 1}') is None


def test_mechanical_filter_drops_findings_outside_the_diff():
    findings = [
        {"file": "src/a.rs", "line": 1, "summary": "in", "scenario": ""},
        {"file": "src/zzz.rs", "line": 1, "summary": "out", "scenario": ""},
    ]
    kept, dropped = pr_review.mechanical_filter(findings, ["src/a.rs", "CHANGELOG.md"])
    assert [f["summary"] for f in kept] == ["in"]
    assert [f["summary"] for f in dropped] == ["out"]


def test_parse_verdicts():
    text = '{"verdicts":[{"index":0,"verdict":"CONFIRMED","reason":"r"},{"index":1,"verdict":"REJECTED","reason":"q"}]}'
    assert pr_review.parse_verdicts(text, 2) == [True, False]
    # 缺的那條＝沒確認（不發），不是確認
    assert pr_review.parse_verdicts('{"verdicts":[{"index":1,"verdict":"CONFIRMED"}]}', 2) == [False, True]
    assert pr_review.parse_verdicts("garbage", 2) is None


# ── 整段流程（假的依賴）─────────────────────────────────────────────

class FakeDeps:
    def __init__(self, commit_text="x\n\nCo-Authored-By: Claude Opus", review=None,
                 verdicts=None, cargo=0, pytest_code=0, changed=("src/a.rs",)):
        self.calls = []
        self._commit_text = commit_text
        self._review = review if review is not None else json.dumps({"findings": [
            {"file": "src/a.rs", "line": 2, "summary": "real bug", "scenario": "boom"},
            {"file": "src/a.rs", "line": 9, "summary": "false alarm", "scenario": "nah"},
            {"file": "src/other.rs", "line": 1, "summary": "not in diff", "scenario": ""},
        ]})
        self._verdicts = verdicts if verdicts is not None else json.dumps({"verdicts": [
            {"index": 0, "verdict": "CONFIRMED", "reason": "yes"},
            {"index": 1, "verdict": "REJECTED", "reason": "no"},
        ]})
        self._cargo = cargo
        self._pytest = pytest_code
        self._changed = list(changed)

    def prepare_worktree(self, pr):
        self.calls.append(("prepare", pr["number"]))
        return Path("/tmp/fake-wt")

    def cleanup(self, wt):
        self.calls.append(("cleanup",))

    def commit_text(self, wt):
        return self._commit_text

    def changed_files(self, wt):
        return self._changed

    def diff(self, wt):
        return "diff --git a/src/a.rs b/src/a.rs\n+x"

    def run_tests(self, wt):
        self.calls.append(("tests",))
        return {"cargo": self._cargo, "pytest": self._pytest, "cargo_tail": "test foo ... FAILED" if self._cargo else ""}

    def ask_model(self, vendor, prompt, wt):
        kind = "verify" if "VERIFY" in prompt else "review"
        self.calls.append(("model", vendor, kind))
        return self._verdicts if kind == "verify" else self._review


PR = {"number": 316, "headRefOid": "deadbeefcafe", "title": "feat: 提醒做完了沒", "url": "u"}


def test_review_pr_posts_only_confirmed_findings():
    deps = FakeDeps()
    result = pr_review.review_pr(PR, deps, checklist="CHECKLIST")
    msg = pr_review.compose_message(PR, result)
    assert "real bug" in msg
    assert "false alarm" not in msg
    assert "not in diff" not in msg
    # Claude 寫的 → codex 審，而且驗證那一步真的被呼叫
    assert ("model", "codex", "review") in deps.calls
    assert ("model", "codex", "verify") in deps.calls
    assert ("cleanup",) in deps.calls
    assert "#316" in msg and "deadbee" in msg


def test_review_pr_codex_author_goes_to_claude():
    deps = FakeDeps(commit_text="x\n\nCo-authored-by: Codex <c@example.invalid>")
    pr_review.review_pr(PR, deps, checklist="C")
    assert ("model", "claude", "review") in deps.calls


def test_unknown_author_runs_tests_but_no_model_and_says_so():
    deps = FakeDeps(commit_text="plain")
    result = pr_review.review_pr(PR, deps, checklist="C")
    msg = pr_review.compose_message(PR, result)
    assert not [c for c in deps.calls if c[0] == "model"]
    assert ("tests",) in deps.calls
    assert "未審" in msg


def test_unparseable_review_is_reported_as_failure_not_clean():
    deps = FakeDeps(review="sorry, I can't")
    result = pr_review.review_pr(PR, deps, checklist="C")
    msg = pr_review.compose_message(PR, result)
    assert "解析失敗" in msg
    assert "沒有確認的問題" not in msg


def test_unparseable_verdicts_post_no_findings_and_say_so():
    deps = FakeDeps(verdicts="???")
    result = pr_review.review_pr(PR, deps, checklist="C")
    msg = pr_review.compose_message(PR, result)
    assert "real bug" not in msg
    assert "驗證" in msg and "失敗" in msg


def test_test_failures_show_exit_codes():
    deps = FakeDeps(cargo=101, pytest_code=1)
    msg = pr_review.compose_message(PR, pr_review.review_pr(PR, deps, checklist="C"))
    assert "cargo test：失敗（exit 101）" in msg
    assert "pytest：失敗（exit 1）" in msg
    assert "FAILED" in msg


def test_clean_pr_message():
    deps = FakeDeps(review='{"findings": []}')
    msg = pr_review.compose_message(PR, pr_review.review_pr(PR, deps, checklist="C"))
    assert "cargo test：通過" in msg and "pytest：通過" in msg
    assert "沒有確認的問題" in msg
    assert ("model", "codex", "verify") not in deps.calls  # 沒東西不用驗


def test_message_fits_telegram_limit():
    many = json.dumps({"findings": [
        {"file": "src/a.rs", "line": i, "summary": "x" * 400, "scenario": "y" * 400} for i in range(40)
    ]})
    verdicts = json.dumps({"verdicts": [{"index": i, "verdict": "CONFIRMED"} for i in range(40)]})
    deps = FakeDeps(review=many, verdicts=verdicts)
    msg = pr_review.compose_message(PR, pr_review.review_pr(PR, deps, checklist="C"))
    assert len(msg) <= 4000


# ── 主迴圈：記錄、dry-run、送出失敗 ─────────────────────────────────

def test_run_records_sha_only_after_post_succeeds(tmp_path):
    state = tmp_path / "state.json"
    posted = []
    deps = FakeDeps()
    pr_review.run_once([PR], deps, state, checklist="C", post=posted.append, dry_run=False)
    assert len(posted) == 1
    assert json.loads(state.read_text()) == {"316": "deadbeefcafe"}
    # 同一個 sha 第二次不審、不發
    pr_review.run_once([PR], deps, state, checklist="C", post=posted.append, dry_run=False)
    assert len(posted) == 1


def test_run_post_failure_does_not_record(tmp_path, capsys):
    state = tmp_path / "state.json"

    def boom(_text):
        raise RuntimeError("telegram down")

    pr_review.run_once([PR], FakeDeps(), state, checklist="C", post=boom, dry_run=False)
    assert not state.exists() or json.loads(state.read_text()) == {}
    error = capsys.readouterr().err
    assert "RuntimeError" in error and "telegram down" not in error


def test_dry_run_never_posts_or_records(tmp_path, capsys):
    state = tmp_path / "state.json"
    posted = []
    pr_review.run_once([PR], FakeDeps(), state, checklist="C", post=posted.append, dry_run=True)
    assert posted == []
    assert not state.exists()
    assert "#316" in capsys.readouterr().out


# ── 外部指令：只跑 cargo test、共用 debug target、不碰 release ───────

def test_test_commands_never_build_release():
    cmds = pr_review.test_commands(Path("/wt"), Path("/repo"))
    flat = [" ".join(c["cmd"]) for c in cmds]
    assert any(f.startswith("cargo test") for f in flat)
    assert not any("--release" in f for f in flat)
    cargo = next(c for c in cmds if c["cmd"][0] == "cargo")
    assert cargo["env"]["CARGO_TARGET_DIR"] == "/repo/target"


def test_model_commands_are_read_only():
    codex = pr_review.MODEL_COMMANDS["codex"](Path("/wt"), Path("/out"))
    assert "read-only" in codex and "--dangerously-bypass-approvals-and-sandbox" not in codex
    claude = pr_review.MODEL_COMMANDS["claude"](Path("/wt"), Path("/out"))
    joined = " ".join(claude)
    assert "bypassPermissions" not in joined
    assert "Read,Grep,Glob" in joined


def test_load_target_reads_owner_chat_and_supervisor_thread(tmp_path):
    cfg = tmp_path / "config.yaml"
    cfg.write_text(
        "roles:\n  owner:\n    chat_id: -100123\n    user_id: 9\n"
        "routing:\n  fallback_agent: Kitchen\n  supervisor_agent: Hub\n"
        "agents:\n  - name: Kitchen\n    thread_id: 3\n  - name: Hub\n    thread_id: 2\n",
        encoding="utf-8",
    )
    assert pr_review.load_target(cfg) == (-100123, 2)


# ── 呼叫點守衛：review_pr 真的走過驗證、main 真的用 run_once ─────────

def _code_only(src: str) -> str:
    lines = [l.split("#", 1)[0] for l in src.splitlines()]
    return "\n".join(lines)


def test_call_site_review_pr_filters_and_verifies_before_returning():
    src = _code_only(_PATH.read_text(encoding="utf-8"))
    body = src.split("def review_pr(", 1)[1].split("\ndef ", 1)[0]
    assert ("mechanical" + "_filter(") in body
    assert ("parse" + "_verdicts(") in body


def test_call_site_main_uses_run_once_and_lock():
    src = _code_only(_PATH.read_text(encoding="utf-8"))
    body = src.split("def main(", 1)[1].split("\ndef ", 1)[0]
    assert ("run" + "_once(") in body
    assert ("flock" + "(") in src


# ── --baseline：把現在開著的 PR 記成已審（不測、不叫模型、不發）────────

from datetime import datetime, timedelta, timezone  # noqa: E402

_TPE = timezone(timedelta(hours=8))
OPEN = [
    {"number": 140, "headRefOid": "aaa", "title": "old", "createdAt": "2026-08-01T00:00:00Z"},
    {"number": 324, "headRefOid": "bbb", "title": "a", "createdAt": "2026-10-25T00:30:00Z"},  # 08:30 台北
    {"number": 325, "headRefOid": "ccc", "title": "b", "createdAt": "2026-10-25T01:30:00Z"},  # 09:30 台北
]


def test_baseline_marks_all_open_prs_with_current_head(tmp_path):
    state = tmp_path / "state.json"
    state.write_text(json.dumps({"99": "zzz", "140": "old-sha"}))
    marked = pr_review.baseline(OPEN, state, before=None, dry_run=False)
    assert marked == [140, 324, 325]
    assert json.loads(state.read_text()) == {"99": "zzz", "140": "aaa", "324": "bbb", "325": "ccc"}


def test_baseline_before_only_takes_prs_created_earlier(tmp_path):
    state = tmp_path / "state.json"
    before = datetime(2026, 10, 25, 9, 0, tzinfo=_TPE)
    marked = pr_review.baseline(OPEN, state, before=before, dry_run=False)
    assert marked == [140, 324]
    assert "325" not in json.loads(state.read_text())


def test_baseline_dry_run_writes_nothing(tmp_path, capsys):
    state = tmp_path / "state.json"
    assert pr_review.baseline(OPEN, state, before=None, dry_run=True) == [140, 324, 325]
    assert not state.exists()
    assert "#324" in capsys.readouterr().out


@pytest.mark.parametrize("text,expected", [
    ("2026-10-25T09:00", datetime(2026, 10, 25, 9, 0, tzinfo=_TPE)),  # 沒寫時區＝台北
    ("2026-10-25 09:00", datetime(2026, 10, 25, 9, 0, tzinfo=_TPE)),
    ("2026-10-25T01:00:00Z", datetime(2026, 10, 25, 9, 0, tzinfo=_TPE)),
    ("2026-10-25T09:00+08:00", datetime(2026, 10, 25, 9, 0, tzinfo=_TPE)),
])
def test_parse_before(text, expected):
    assert pr_review.parse_before(text) == expected


def test_parse_before_rejects_garbage():
    with pytest.raises(ValueError):
        pr_review.parse_before("昨天")


def test_main_baseline_never_tests_models_or_posts(tmp_path, monkeypatch):
    checklist = tmp_path / "c.md"
    checklist.write_text("C")
    monkeypatch.setattr(pr_review, "STATE_DIR", tmp_path)
    monkeypatch.setattr(pr_review, "list_open_prs", lambda only: list(OPEN))

    def forbidden(*a, **k):
        raise AssertionError("baseline 不該碰這個")

    monkeypatch.setattr(pr_review, "RealDeps", forbidden)
    monkeypatch.setattr(pr_review, "make_poster", forbidden)
    monkeypatch.setattr(pr_review, "load_target", forbidden)
    monkeypatch.setattr(pr_review, "_load_token", forbidden)
    monkeypatch.setattr(pr_review, "run_once", forbidden)
    rc = pr_review.main(["--baseline", "--before", "2026-10-25T09:00", "--checklist", str(checklist)])
    assert rc == 0
    assert json.loads((tmp_path / "state.json").read_text()) == {"140": "aaa", "324": "bbb"}


def test_main_before_requires_baseline(tmp_path):
    checklist = tmp_path / "c.md"
    checklist.write_text("C")
    with pytest.raises(SystemExit):
        pr_review.main(["--before", "2026-10-25T09:00", "--checklist", str(checklist)])


def test_list_open_prs_asks_gh_for_created_at():
    src = _code_only(_PATH.read_text(encoding="utf-8"))
    body = src.split("def list_open_prs(", 1)[1].split("\ndef ", 1)[0]
    assert "createdAt" in body


# ── 審查失敗不記已審：隔晚重試，同一 commit 連敗 2 次才記 ──────────────

@pytest.mark.parametrize("status,failed", [
    ("model_error:codex exit 1", True),
    ("verify_error:timeout", True),
    ("review_unparseable", True),
    ("verify_unparseable", True),
    ("ok", False),
    ("unreviewed", False),  # 看不出作者是確定的結果，重跑也一樣
])
def test_is_review_failure(status, failed):
    assert pr_review.is_review_failure({"status": status}) is failed


def test_failed_review_retries_next_night_then_gives_up_after_two(tmp_path):
    state = tmp_path / "state.json"
    posted = []
    deps = FakeDeps(review="sorry, I can't")
    pr_review.run_once([PR], deps, state, checklist="C", post=posted.append, dry_run=False)
    assert len(posted) == 1 and "明晚重試" in posted[0]
    saved = json.loads(state.read_text())
    assert "316" not in saved
    assert pr_review.needs_review(saved, PR)
    # 第二晚：同一個 commit 又失敗 → 這次記已審、說不再重試
    pr_review.run_once([PR], deps, state, checklist="C", post=posted.append, dry_run=False)
    assert len(posted) == 2 and "不再重試" in posted[1]
    assert json.loads(state.read_text()) == {"316": "deadbeefcafe"}
    # 第三晚：不審不發
    pr_review.run_once([PR], deps, state, checklist="C", post=posted.append, dry_run=False)
    assert len(posted) == 2


def test_model_error_counts_as_failure(tmp_path):
    class Boom(FakeDeps):
        def ask_model(self, vendor, prompt, wt):
            raise RuntimeError("rate limited")

    state = tmp_path / "state.json"
    posted = []
    pr_review.run_once([PR], Boom(), state, checklist="C", post=posted.append, dry_run=False)
    assert "316" not in json.loads(state.read_text())


def test_failure_count_is_per_commit(tmp_path):
    state = tmp_path / "state.json"
    posted = []
    bad = FakeDeps(review="garbage")
    pr_review.run_once([PR], bad, state, checklist="C", post=posted.append, dry_run=False)
    new_head = dict(PR, headRefOid="feedface0000")
    pr_review.run_once([new_head], bad, state, checklist="C", post=posted.append, dry_run=False)
    # 新 commit 第一次失敗，不是「連敗 2 次」
    assert "316" not in json.loads(state.read_text())
    assert "明晚重試" in posted[-1]


def test_success_after_failure_clears_the_counter(tmp_path):
    state = tmp_path / "state.json"
    posted = []
    pr_review.run_once([PR], FakeDeps(review="garbage"), state, checklist="C", post=posted.append, dry_run=False)
    pr_review.run_once([PR], FakeDeps(), state, checklist="C", post=posted.append, dry_run=False)
    assert json.loads(state.read_text()) == {"316": "deadbeefcafe"}


def test_failed_review_post_failure_does_not_count(tmp_path):
    state = tmp_path / "state.json"

    def boom(_text):
        raise RuntimeError("telegram down")

    bad = FakeDeps(review="garbage")
    pr_review.run_once([PR], bad, state, checklist="C", post=boom, dry_run=False)
    posted = []
    pr_review.run_once([PR], bad, state, checklist="C", post=posted.append, dry_run=False)
    # 第一次沒送到不算一敗；這是第一個「送出的」失敗 → 還要重試
    assert "明晚重試" in posted[0]
    assert "316" not in json.loads(state.read_text())


def test_dry_run_failure_records_nothing(tmp_path):
    state = tmp_path / "state.json"
    pr_review.run_once([PR], FakeDeps(review="garbage"), state, checklist="C", post=print, dry_run=True)
    assert not state.exists()


def test_main_baseline_does_not_need_the_checklist(tmp_path, monkeypatch):
    # --baseline 不審、不讀清單；清單檔不在也要能標已審。
    monkeypatch.setattr(pr_review, "STATE_DIR", tmp_path)
    monkeypatch.setattr(pr_review, "list_open_prs", lambda only: list(OPEN))
    rc = pr_review.main(["--baseline", "--checklist", str(tmp_path / "missing.md")])
    assert rc == 0
    assert set(json.loads((tmp_path / "state.json").read_text())) == {"140", "324", "325"}


def test_main_review_still_requires_the_checklist(tmp_path, monkeypatch):
    monkeypatch.setattr(pr_review, "STATE_DIR", tmp_path)

    def forbidden(*a, **k):
        raise AssertionError("清單不在就不該開始審")

    monkeypatch.setattr(pr_review, "list_open_prs", forbidden)
    monkeypatch.setattr(pr_review, "run_once", forbidden)
    with pytest.raises(SystemExit, match="審查清單"):
        pr_review.main(["--dry-run", "--checklist", str(tmp_path / "missing.md")])
    assert not (tmp_path / "state.json").exists()


# ── 主 agent 名稱來自設定（不寫死）──────────────────────────────────

def test_main_agent_name_is_supervisor_else_fallback(tmp_path):
    cfg = tmp_path / "config.yaml"
    cfg.write_text("routing:\n  fallback_agent: Kitchen\n", encoding="utf-8")
    assert pr_review.main_agent_name(tmp_path) == "Kitchen"
    cfg.write_text("routing:\n  fallback_agent: Kitchen\n  supervisor_agent: Hub\n", encoding="utf-8")
    assert pr_review.main_agent_name(tmp_path) == "Hub"


def test_main_agent_name_fails_loudly_instead_of_guessing(tmp_path):
    with pytest.raises(RuntimeError):
        pr_review.main_agent_name(tmp_path)
    (tmp_path / "config.yaml").write_text("routing:\n  classifier_model: a\n", encoding="utf-8")
    with pytest.raises(RuntimeError):
        pr_review.main_agent_name(tmp_path)


def test_load_target_follows_the_fallback_when_no_supervisor(tmp_path):
    cfg = tmp_path / "config.yaml"
    cfg.write_text(
        "roles:\n  owner:\n    chat_id: 5\nrouting:\n  fallback_agent: Kitchen\n"
        "agents:\n  - name: Kitchen\n    thread_id: 3\n  - name: Hub\n    thread_id: 2\n",
        encoding="utf-8",
    )
    assert pr_review.load_target(cfg) == (5, 3)


# ── 故意的設計旁要寫理由：規則要真的送到審查模型手上 ─────────────────

class _Capturing(FakeDeps):
    def __init__(self, *a, **k):
        super().__init__(*a, **k)
        self.prompts = []

    def ask_model(self, vendor, prompt, wt):
        self.prompts.append(prompt)
        return super().ask_model(vendor, prompt, wt)


def test_review_call_site_sends_the_deliberate_behaviour_rule():
    # 斷言在呼叫點：攔 review_pr 實際交給模型的提示，不是只測 review_prompt 函式。
    deps = _Capturing()
    pr_review.review_pr(PR, deps, checklist="CHECKLIST")
    review, verify = deps.prompts[0], deps.prompts[1]
    assert "故意" in review
    assert f"每處最多 {pr_review.REASON_MAX_LINES} 行" in review
    assert "只講功能上的理由" in review
    # 有理由的不因「看起來像漏做」被報；沒理由的要報、而且認得出來。
    assert "把理由當成前提" in review
    assert f"「{pr_review.MISSING_REASON}：」" in review
    # 驗證那一步要知道這類條目不是在說「會出錯」，否則會被整批否決。
    assert pr_review.MISSING_REASON in verify and "CONFIRMED" in verify


def _reason_above(src: str, needle: str) -> list[str]:
    """`needle` 那一行正上方連續的註解行（由上到下）。"""
    lines = src.splitlines()
    at = next(i for i, l in enumerate(lines) if needle in l and not l.lstrip().startswith("//"))
    out = []
    for l in reversed(lines[:at]):
        if not l.lstrip().startswith("//"):
            break
        out.append(l.strip())
    return out[::-1]


def test_reason_above_reads_only_the_comment_block_touching_the_line():
    src = "// far\n\nlet a = 1;\n    // one\n    // two\n    skip_if_busy();\n"
    assert _reason_above(src, "skip_if_busy(") == ["// one", "// two"]
    assert _reason_above("let a = 1;\nskip_if_busy();\n", "skip_if_busy(") == []


def test_the_place_the_rules_point_at_carries_a_reason_within_the_limit():
    # 規範拿來當例子的那一處：夜間維護遇到該 agent 的回合在跑就整個略過。
    src = (ROOT / "src" / "cron" / "maintenance.rs").read_text(encoding="utf-8")
    body = src.split("async fn run_agent_maintenance(", 1)[1]
    reason = _reason_above(body, "agent_turn::" + "try_acquire(&agent.handle) else {")
    assert 1 <= len(reason) <= pr_review.REASON_MAX_LINES, reason
    assert "on purpose" in " ".join(reason).lower(), reason
