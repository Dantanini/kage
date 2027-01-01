#!/usr/bin/env python3
"""pr_gate.py — pr.sh 開完 PR 一定跑的審查閘。

「開 PR 當下就審」原本靠自律（手動 codex review）；這支把它變成 pr.sh 的一部分：
沒審完不算開完。

審查者（`<data_dir>/config.yaml` 的 `review.reviewer`，或 --reviewer）：
  cross_vendor（預設）  作者是 claude → codex 審；codex → claude；gemini → claude
  claude[:<model>]      固定 claude（可指定模型）
  codex[:<model>]       固定 codex
  local:<model>         本機模型（ollama run <model>；只看 diff，不能翻檔）
作者廠商：kage 啟動 agent 時寫進環境變數 KAGE_AUTHOR_VENDOR（程式給，不是 agent
自報）。沒有這個變數＝人手開的 → 看 commit trailer；還看不出 → 預設 codex，並說出來。

流程（同一個 head sha 只審一次）：
  1. commit status「kage-review」設 pending
  2. 審查模型（唯讀）照 kage PR 清單回 JSON 問題清單，每條帶 P0／P1／P2
  3. 只留指到這支 PR 改到的檔的；再叫一次模型逐條驗證，只算 CONFIRMED 的
  4. PR 留言＋存 <data_dir>/pr-review/reviews/<PR>.json
  5. 有確認的 P0／P1 且 trigger＝normal_use（平常使用就會碰到）→ status failure、
     exit 3（作者修完 push 再跑 pr.sh）；退回滿 MAX_ROUNDS 輪（5）仍不過 → exit 4
     （交 owner，之後不再叫模型）；其餘（P2、或 trigger 不是 normal_use）照列在留言
     的不擋區、附白話原因；沒有會擋的 → status success、exit 0；
     擋不擋由程式判斷，不由模型：沒有問題＝過關，回空清單是正常結果；
     審查本身失敗（模型錯、輸出解析不了）→ status error、exit 5（不算一輪、不算過）

離開碼：0 過／2 用法或設定錯／3 退回作者／4 交 owner／5 審查失敗，重跑
"""

from __future__ import annotations

import argparse
import fcntl
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from datetime import datetime
from pathlib import Path

_HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("pr_review", _HERE / "pr_review.py")
pr_review = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pr_review)

REPO_SLUG = pr_review.REPO_SLUG
BASE = pr_review.BASE
DATA_DIR = pr_review.DATA_DIR
REVIEWS_DIR = DATA_DIR / "pr-review" / "reviews"
STATUS_CONTEXT = "kage-review"
AUTHOR_ENV = "KAGE_AUTHOR_VENDOR"  # 同 src/bot/vendor.rs 的 AUTHOR_ENV
RULES = 2                          # 審查規則版本：2＝只擋 normal_use 的 P0／P1（舊紀錄沒有這欄）
MAX_ROUNDS = 5
BLOCKING = ("P0", "P1")
SEVERITIES = ("P0", "P1", "P2")
# 問題在什麼情況下才會發生。只有 normal_use 的 P0／P1 會擋；其餘列在留言、不擋。
TRIGGER_DEFAULT = "normal_use"     # 沒寫或看不懂＝擋（同「看不懂的嚴重度當 P1」的保守）
TRIGGERS = {
    "normal_use": "一般使用者操作、正常的重啟／部署／逾時／網路失敗就會碰到",
    "manual_edit": "要手改 kage 內部檔或設定（schedule.yaml、state.json、config…）才會發生",
    "rare_race": "要特定時刻巧合、極窄的時間窗才會發生",
    "pre_existing": "develop 原本就這樣，不是這支 PR 帶來的",
    "test_only": "程式行為正確，只是測試或守衛可以更嚴",
}
TRIGGER_WHY = {
    "manual_edit": "只有手改內部檔才會發生",
    "rare_race": "時間窗極窄",
    "pre_existing": "develop 原本就這樣",
    "test_only": "只是測試可以更嚴",
}
MISSING_REASON_WHY = "行為是故意的，只是旁邊缺理由註解"
MODEL_TIMEOUT = pr_review.MODEL_TIMEOUT

EXIT_OK, EXIT_USAGE, EXIT_FIX, EXIT_OWNER, EXIT_ERROR = 0, 2, 3, 4, 5

# ── 廠商（窮盡表；vendor.rs 加一家，tests/test_pr_gate.py 會紅）────────────
CROSS_REVIEWER = {"claude": "codex", "codex": "claude", "gemini": "claude"}
DEFAULT_REVIEWER = "codex"   # 作者不明（人手開的）時


def _codex_cmd(model, wt: Path, out: Path) -> list[str]:
    cmd = ["codex", "exec", "-s", "read-only", "-C", str(wt), "--ephemeral",
           "--skip-git-repo-check", "-o", str(out)]
    if model:
        cmd += ["-m", model]
    return cmd + ["-"]


def _claude_cmd(model, wt: Path, out: Path) -> list[str]:
    cmd = ["claude", "--print", "--output-format", "text",
           "--permission-mode", "default", "--allowedTools", "Read,Grep,Glob"]
    if model:
        cmd += ["--model", model]
    return cmd


def _local_cmd(model, wt: Path, out: Path) -> list[str]:
    return ["ollama", "run", model]


REVIEWER_COMMANDS = {"claude": _claude_cmd, "codex": _codex_cmd, "local": _local_cmd}


def reviewer_cmd(vendor: str, model, wt: Path, out: Path) -> list[str]:
    return REVIEWER_COMMANDS[vendor](model, wt, out)


# ── 設定 ───────────────────────────────────────────────────────────

def parse_spec(text: str) -> tuple[str, str | None]:
    t = (text or "").strip()
    kind, sep, model = t.partition(":")
    if kind == "cross_vendor" and not sep:
        return "cross_vendor", None
    if kind in ("claude", "codex"):
        if sep and not model:
            raise ValueError(f"審查者設定少了模型名：{text!r}")
        return kind, (model or None)
    if kind == "local" and model:
        return "local", model
    raise ValueError(f"看不懂的審查者設定：{text!r}"
                     "（用 cross_vendor／claude[:模型]／codex[:模型]／local:模型）")


def load_spec(config_path: Path) -> str:
    try:
        import yaml
        cfg = yaml.safe_load(config_path.read_text(encoding="utf-8")) or {}
    except FileNotFoundError:
        return "cross_vendor"
    review = cfg.get("review") or {}
    return str(review.get("reviewer") or "cross_vendor")


def choose_reviewer(spec: str, author_env: str | None, commit_text: str) -> dict:
    kind, model = parse_spec(spec)
    if kind != "cross_vendor":
        return {"vendor": kind, "model": model, "why": f"設定固定用 {spec.strip()}"}
    author = (author_env or "").strip()
    if author:
        if author not in CROSS_REVIEWER:
            raise ValueError(f"{AUTHOR_ENV}={author!r} 不是 kage 認得的廠商")
        return {"vendor": CROSS_REVIEWER[author], "model": None,
                "why": f"作者 {author}（kage 給的）→ 跨廠商"}
    trailer, why = pr_review.detect_author_vendor(commit_text or "")
    if trailer:
        return {"vendor": CROSS_REVIEWER[trailer], "model": None,
                "why": f"沒有 {AUTHOR_ENV}，{why} → 跨廠商"}
    return {"vendor": DEFAULT_REVIEWER, "model": None,
            "why": f"沒有 {AUTHOR_ENV}、{why} → 用預設 {DEFAULT_REVIEWER}"}


# ── 解析 ───────────────────────────────────────────────────────────

def parse_findings(text: str) -> list[dict] | None:
    data = pr_review._extract_json(text or "")
    if not isinstance(data, dict) or not isinstance(data.get("findings"), list):
        return None
    out = []
    for f in data["findings"]:
        if not isinstance(f, dict) or not f.get("file") or not f.get("summary"):
            # 格式不對的一條不能安靜丟掉——丟光了就變成「沒問題」（#347 自審）。
            return None
        sev = str(f.get("severity", "")).strip().upper()
        trig = str(f.get("trigger", "")).strip().lower()
        out.append({
            "file": str(f["file"]),
            "line": f.get("line"),
            "summary": str(f["summary"]),
            "scenario": str(f.get("scenario", "")),
            # 看不懂的嚴重度當擋（寧可多退一次，不讓真問題靠格式錯混過去）。
            "severity": sev if sev in SEVERITIES else "P1",
            "trigger": trig if trig in TRIGGERS else TRIGGER_DEFAULT,
        })
    return out


def is_missing_reason(f: dict) -> bool:
    """故意的行為旁邊缺理由註解（審查提示要求這類條目的 summary 以固定字樣開頭）。"""
    return f["summary"].lstrip().startswith(pr_review.MISSING_REASON)


def is_blocking(f: dict) -> bool:
    """擋不擋由程式決定：P0／P1 而且平常使用就會碰到。"""
    # 缺理由註解故意不擋，不管模型標成什麼：行為本身沒有錯，退回一輪只為了補兩三行註解不划算，
    # 列在留言裡讓作者下一次 push 順手補。
    if is_missing_reason(f):
        return False
    return f["severity"] in BLOCKING and f.get("trigger", TRIGGER_DEFAULT) == "normal_use"


def non_blocking_reason(f: dict) -> str:
    if is_missing_reason(f):
        return MISSING_REASON_WHY
    if f.get("trigger", TRIGGER_DEFAULT) != "normal_use":
        return TRIGGER_WHY[f["trigger"]]
    return "嚴重度只有 P2"


def _trigger_lines() -> str:
    return "\n".join(f"  {k}＝{v}" for k, v in TRIGGERS.items())


def review_prompt(pr: dict, checklist: str, diff: str) -> str:
    base = pr_review.review_prompt(pr, checklist, diff)
    return base.replace(
        '"scenario": "什麼輸入→什麼錯"}',
        '"scenario": "什麼輸入→什麼錯", "severity": "P1", "trigger": "normal_use"}',
    ) + f"""
每一條都要有 severity：P0＝資料遺失／安全／線上會壞；P1＝確定會出錯的 bug、漏接呼叫點、
假守衛測試；P2＝邊角情況、可以之後再修。拿不準就照實寫 P2 並在 scenario 說明。

每一條也要有 trigger（這個問題在什麼情況下才會發生），值只能是下面五個之一：
{_trigger_lines()}
拿不準就選最接近的並在 scenario 說明；只有 normal_use 的 P0／P1 會擋下這支 PR，其餘只會列出來。

回空清單是正常、預期的結果：沒有問題就回 {{"findings": []}}，不要為了有東西可報而找問題。
"""


def parse_verdicts(text: str, n: int) -> list[bool] | None:
    """嚴格版：n 條每一條都要有 CONFIRMED／REJECTED，漏一條或看不懂＝None（審查失敗）。
    pr_review 的寬鬆版把漏判的補成 False——在閘門裡那等於沒驗證就放行。"""
    data = pr_review._extract_json(text or "")
    if not isinstance(data, dict) or not isinstance(data.get("verdicts"), list):
        return None
    got: dict[int, bool] = {}
    for v in data["verdicts"]:
        if not isinstance(v, dict) or not isinstance(v.get("index"), int):
            continue
        word = str(v.get("verdict", "")).strip().upper()
        if word not in ("CONFIRMED", "REJECTED") or not 0 <= v["index"] < n:
            continue
        got[v["index"]] = word == "CONFIRMED"
    if len(got) != n:
        return None
    return [got[i] for i in range(n)]


def parse_trigger_fixes(text: str) -> dict[int, str]:
    """驗證者對 CONFIRMED 的條目給的 trigger 更正（看不懂的值忽略）。"""
    data = pr_review._extract_json(text or "")
    out: dict[int, str] = {}
    if isinstance(data, dict) and isinstance(data.get("verdicts"), list):
        for v in data["verdicts"]:
            if (isinstance(v, dict) and isinstance(v.get("index"), int)
                    and str(v.get("verdict", "")).strip().upper() == "CONFIRMED"):
                t = str(v.get("trigger", "")).strip().lower()
                if t in TRIGGERS:
                    out[v["index"]] = t
    return out


def verify_prompt(pr: dict, findings: list[dict], diff: str) -> str:
    # 附 diff：local 審查者不能讀檔，其他家也省得重翻。
    if len(diff) > pr_review.DIFF_LIMIT:
        diff = diff[: pr_review.DIFF_LIMIT] + "\n…（diff 太長，後段截掉）"
    triggers = "\n".join(f"[{i}] trigger＝{f.get('trigger', TRIGGER_DEFAULT)}"
                         for i, f in enumerate(findings))
    return (pr_review.verify_prompt(pr, findings)
            + "\n初審給的 trigger 分類（要核對它對不對）：\n" + triggers + "\n"
            + "\nCONFIRMED 要同時確認兩件事：(1) 照描述的情境真的會出錯；(2) 這條標的 trigger 分類正確"
            "（標 normal_use 的，要真的是一般使用者操作或正常的重啟／部署／逾時／網路失敗就會碰到；"
            "實際上要手改內部檔、極窄時間窗、develop 原本就這樣、只是測試可以更嚴的，都不算）。"
            "問題本身不成立就判 REJECTED；問題成立但初審的 trigger 標錯，判 CONFIRMED 並在該條 verdict "
            "加 \"trigger\": \"<正確的值>\" 更正（標太輕的真問題才不會被漏掉，標太重的也不會硬擋）。\n每一條都要給判決（漏判＝審查失敗）。\n\n=== diff（develop...head）===\n" + diff + "\n")


# ── 紀錄 ───────────────────────────────────────────────────────────

def _record_path(reviews_dir: Path, number: int) -> Path:
    return reviews_dir / f"{number}.json"


def load_record(reviews_dir: Path, number: int) -> dict:
    try:
        return json.loads(_record_path(reviews_dir, number).read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {"pr": number, "rounds": [], "passed": False, "needs_owner": False, "sha": None}


def save_record(reviews_dir: Path, rec: dict) -> None:
    reviews_dir.mkdir(parents=True, exist_ok=True)
    path = _record_path(reviews_dir, rec["pr"])
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(rec, ensure_ascii=False, indent=1), encoding="utf-8")
    os.replace(tmp, path)


def blocked_rounds(rec: dict) -> int:
    return sum(1 for r in rec.get("rounds", [])
               if r.get("status") == "blocked" and not r.get("superseded"))


def _stale(r: dict) -> bool:
    """舊規則（沒有 rules 欄或版本較舊）退回的一輪：新規則下同一個 head 要重審。"""
    return r.get("status") == "blocked" and r.get("rules", 1) < RULES


def _fmt(f: dict) -> str:
    s = f"- [{f['severity']}｜{f.get('trigger', TRIGGER_DEFAULT)}] {f['file']}:{f.get('line')} — {f['summary']}"
    if f.get("scenario"):
        s += f"｜{f['scenario']}"
    return s[:700]


def compose_comment(pr: dict, reviewer: dict, rnd: dict, rec: dict) -> str:
    who = reviewer["vendor"] + (f":{reviewer['model']}" if reviewer.get("model") else "")
    head = f"### kage-review（{who}）— {rnd['sha'][:7]}\n{reviewer['why']}\n"
    st = rnd["status"]
    if st == "error":
        return head + f"\n審查失敗：{rnd.get('error', '')}\n結果不明，不是沒問題；重跑 pr.sh。"
    lines = [head]
    if rnd["blocking"]:
        n = blocked_rounds(rec)
        tail = (f"退回滿 {MAX_ROUNDS} 輪仍未過，交 owner 決定。" if rec.get("needs_owner")
                else f"第 {n} 輪退回（最多 {MAX_ROUNDS} 輪）：修完 push 再跑 scripts/pr.sh。")
        lines.append(f"**{len(rnd['blocking'])} 條確認過、平常使用就會碰到的 P0／P1，{tail}**")
        lines += [_fmt(f) for f in rnd["blocking"]]
    else:
        lines.append("沒有確認的、平常使用就會碰到的 P0／P1。")
    if rnd["other"]:
        lines.append("\n不擋（列出供參考，附原因）：")
        lines += [_fmt(f) + f"（不擋：{non_blocking_reason(f)}）" for f in rnd["other"]]
    extra = []
    if rnd.get("rejected"):
        extra.append(f"{rnd['rejected']} 條驗證後否決")
    if rnd.get("outside"):
        extra.append(f"{rnd['outside']} 條指到 PR 沒改的檔，丟掉")
    if extra:
        lines.append("（另 " + "、".join(extra) + "）")
    lines.append("\nmerge 仍由 owner 決定。")
    return "\n".join(lines)


# ── 主流程 ─────────────────────────────────────────────────────────

def _now() -> str:
    return datetime.now(pr_review.TAIPEI).isoformat(timespec="seconds")


def run_gate(pr: dict, deps, reviews_dir: Path, spec: str, author_env: str | None,
             checklist: str) -> int:
    number, sha = pr["number"], pr["headRefOid"]
    local = deps.head_sha()
    if local != sha:
        print(f"❌ 本機 HEAD {local[:7]} 跟 PR #{number} 的 head {sha[:7]} 不同：先 push 再跑。",
              file=sys.stderr)
        return EXIT_USAGE
    if deps.is_dirty():
        print("❌ 工作目錄有未 commit 的改動：審查模型讀的是工作目錄，審到的不會是這個 SHA。"
              "先 commit／stash。", file=sys.stderr)
        return EXIT_USAGE
    rec = load_record(reviews_dir, number)
    # 上限是程式政策；舊紀錄（2／3 輪上限時存的 needs_owner）保留歷史，
    # 只用 blocked_rounds 重新計算衍生的等待旗標，不看舊旗標。
    needs_owner = not rec.get("passed", False) and blocked_rounds(rec) >= MAX_ROUNDS
    if rec.get("needs_owner") != needs_owner:
        rec["needs_owner"] = needs_owner
        save_record(reviews_dir, rec)

    if rec.get("needs_owner"):
        print(f"⛔ PR #{number} 已退回 {MAX_ROUNDS} 輪，交 owner 決定（不再叫模型）。", file=sys.stderr)
        deps.set_status(sha, "failure", f"退回 {MAX_ROUNDS} 輪未過，交 owner")
        return EXIT_OWNER
    last = next((r for r in reversed(rec["rounds"])
                 if r["sha"] == sha and r["status"] != "error" and not _stale(r)), None)
    if last is not None:
        if last["status"] == "passed":
            print(f"✅ PR #{number} {sha[:7]} 已審過。")
            deps.set_status(sha, "success", "已審過")
            return EXIT_OK
        print(f"↩ PR #{number} {sha[:7]} 已退回過、沒有新 commit：先修。", file=sys.stderr)
        for f in last["blocking"]:
            print(_fmt(f), file=sys.stderr)
        deps.set_status(sha, "failure", "退回，待作者修")
        return EXIT_FIX

    try:
        reviewer = choose_reviewer(spec, author_env, deps.commit_text())
    except ValueError as e:
        print(f"❌ {e}", file=sys.stderr)
        deps.set_status(sha, "error", "審查者設定錯")
        return EXIT_USAGE
    print(f"🔎 kage-review：{reviewer['vendor']}{':' + reviewer['model'] if reviewer['model'] else ''}"
          f"（{reviewer['why']}）")
    deps.set_status(sha, "pending", f"{reviewer['vendor']} 審查中")

    rnd = {"sha": sha, "at": _now(), "reviewer": reviewer["vendor"], "model": reviewer["model"], "rules": RULES,
           "status": "", "blocking": [], "other": [], "rejected": 0, "outside": 0}

    def fail(why: str) -> int:
        rnd["status"], rnd["error"] = "error", why
        rec["rounds"].append(rnd)
        rec["passed"] = False
        save_record(reviews_dir, rec)
        deps.comment(compose_comment(pr, reviewer, rnd, rec))
        deps.set_status(sha, "error", why[:120])
        print(f"❌ 審查沒完成：{why}（重跑 pr.sh）", file=sys.stderr)
        return EXIT_ERROR

    diff = deps.diff()
    try:
        raw = deps.ask(reviewer, review_prompt(pr, checklist, diff))
    except Exception as e:  # noqa: BLE001
        return fail(f"審查模型錯誤：{str(e)[:200]}")
    findings = parse_findings(raw)
    if findings is None:
        return fail("審查輸出解析不了")
    kept, outside = pr_review.mechanical_filter(findings, deps.changed_files())
    rnd["outside"] = len(outside)
    confirmed: list[dict] = []
    if kept:
        try:
            vraw = deps.ask(reviewer, verify_prompt(pr, kept, diff))
        except Exception as e:  # noqa: BLE001
            return fail(f"驗證模型錯誤：{str(e)[:200]}")
        verdicts = parse_verdicts(vraw, len(kept))
        if verdicts is None:
            return fail("驗證輸出解析不了或漏判")
        fixes = parse_trigger_fixes(vraw)
        confirmed = [{**f, "trigger": fixes.get(i, f["trigger"])}
                     for i, (f, ok) in enumerate(zip(kept, verdicts)) if ok]
        rnd["rejected"] = len(kept) - len(confirmed)
    if deps.head_sha() != sha:
        return fail("審查期間 HEAD 變了，結果不算這個 SHA")
    rnd["blocking"] = [f for f in confirmed if is_blocking(f)]
    rnd["other"] = [f for f in confirmed if not is_blocking(f)]
    rnd["status"] = "blocked" if rnd["blocking"] else "passed"
    for r in rec["rounds"]:
        if r["sha"] == sha and _stale(r):
            r["superseded"] = True   # 舊規則的退回由這一輪取代：保留紀錄、不再計輪
    rec["rounds"].append(rnd)
    rec["sha"] = sha
    rec["passed"] = not rnd["blocking"]
    if rnd["blocking"] and blocked_rounds(rec) >= MAX_ROUNDS:
        rec["needs_owner"] = True
    save_record(reviews_dir, rec)
    deps.comment(compose_comment(pr, reviewer, rnd, rec))

    if rec["passed"]:
        deps.set_status(sha, "success", f"{reviewer['vendor']} 審過" +
                        (f"（{len(rnd['other'])} 條不擋）" if rnd["other"] else ""))
        print(f"✅ 審過{'，不擋 ' + str(len(rnd['other'])) + ' 條見 PR 留言' if rnd['other'] else ''}。")
        return EXIT_OK
    for f in rnd["blocking"]:
        print(_fmt(f), file=sys.stderr)
    if rec["needs_owner"]:
        deps.set_status(sha, "failure", f"退回 {MAX_ROUNDS} 輪未過，交 owner")
        print(f"⛔ 退回滿 {MAX_ROUNDS} 輪，交 owner。", file=sys.stderr)
        return EXIT_OWNER
    deps.set_status(sha, "failure", f"{len(rnd['blocking'])} 條 P0/P1（normal_use）")
    print(f"↩ 第 {blocked_rounds(rec)} 輪退回：修完 push 再跑 scripts/pr.sh。", file=sys.stderr)
    return EXIT_FIX


# ── 真的依賴 ───────────────────────────────────────────────────────

class RealDeps:
    def __init__(self, repo: Path, number: int):
        self.repo, self.number = repo, number

    def _git(self, *args) -> str:
        return subprocess.run(["git", *args], cwd=self.repo, check=True,
                              capture_output=True, text=True).stdout

    def head_sha(self) -> str:
        return self._git("rev-parse", "HEAD").strip()

    def is_dirty(self) -> bool:
        return bool(self._git("status", "--porcelain", "--untracked-files=no").strip())

    def commit_text(self) -> str:
        return self._git("log", "--format=%an%n%B", f"origin/{BASE}..HEAD")

    def changed_files(self) -> list[str]:
        return [l for l in self._git("diff", "--name-only", f"origin/{BASE}...HEAD").splitlines() if l]

    def diff(self) -> str:
        return self._git("diff", f"origin/{BASE}...HEAD")

    def ask(self, reviewer: dict, prompt: str) -> str:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "last.txt"
            cmd = reviewer_cmd(reviewer["vendor"], reviewer["model"], self.repo, out)
            p = subprocess.run(cmd, cwd=self.repo, input=prompt, capture_output=True,
                               text=True, timeout=MODEL_TIMEOUT)
            if p.returncode != 0:
                raise RuntimeError(f"{cmd[0]} exit {p.returncode}: {(p.stderr or p.stdout)[-200:]}")
            return out.read_text(encoding="utf-8") if out.exists() else p.stdout

    def set_status(self, sha: str, state: str, desc: str) -> None:
        # 寫不進去不擋（GitHub 暫時連不上時審查結果照樣在本機紀錄與離開碼裡）。
        p = subprocess.run(
            ["gh", "api", "-X", "POST", f"repos/{REPO_SLUG}/statuses/{sha}",
             "-f", f"state={state}", "-f", f"context={STATUS_CONTEXT}",
             "-f", f"description={desc[:140]}"],
            capture_output=True, text=True)
        if p.returncode != 0:
            print(f"⚠ commit status 沒寫進去：{(p.stderr or p.stdout)[-200:]}", file=sys.stderr)

    def comment(self, body: str) -> None:
        p = subprocess.run(["gh", "pr", "comment", str(self.number), "--repo", REPO_SLUG,
                            "--body-file", "-"], input=body, capture_output=True, text=True)
        if p.returncode != 0:
            print(f"⚠ PR 留言沒貼上：{(p.stderr or p.stdout)[-200:]}", file=sys.stderr)


def fetch_pr(number: int) -> dict:
    raw = subprocess.run(["gh", "pr", "view", str(number), "--repo", REPO_SLUG,
                          "--json", "number,title,headRefOid,state,baseRefName"],
                         check=True, capture_output=True, text=True).stdout
    return json.loads(raw)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--pr", type=int, required=True)
    ap.add_argument("--repo", type=Path, default=Path.cwd())
    ap.add_argument("--reviewer", help="蓋過 config 的 review.reviewer")
    ap.add_argument("--checklist", type=Path, default=pr_review.DEFAULT_CHECKLIST)
    args = ap.parse_args(argv)
    if not args.checklist.exists():
        print(f"❌ 找不到審查清單：{args.checklist}", file=sys.stderr)
        return EXIT_USAGE
    spec = args.reviewer or load_spec(DATA_DIR / "config.yaml")
    try:
        parse_spec(spec)
    except ValueError as e:
        print(f"❌ {e}", file=sys.stderr)
        return EXIT_USAGE
    try:
        pr = fetch_pr(args.pr)
    except subprocess.CalledProcessError as e:
        print(f"❌ 查不到 PR #{args.pr}：{(e.stderr or '')[-200:]}", file=sys.stderr)
        return EXIT_ERROR
    if pr.get("state") != "OPEN":
        print(f"PR #{args.pr} 是 {pr.get('state')}，不審。")
        return EXIT_OK
    if pr.get("baseRefName") != BASE:
        print(f"❌ PR #{args.pr} 開到 {pr.get('baseRefName')}，不是 {BASE}：不審、不給過。", file=sys.stderr)
        return EXIT_USAGE
    # diff 跟改動檔清單都對 origin/develop 算；舊的 develop 會審到已經合進去的東西。
    fetched = subprocess.run(["git", "fetch", "-q", "origin", BASE], cwd=args.repo,
                             capture_output=True, text=True)
    if fetched.returncode != 0:
        print(f"❌ 更新 origin/{BASE} 失敗，不審：{fetched.stderr[-200:]}", file=sys.stderr)
        return EXIT_ERROR
    REVIEWS_DIR.mkdir(parents=True, exist_ok=True)
    lock = open(REVIEWS_DIR / f"{args.pr}.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print(f"❌ PR #{args.pr} 另一個審查正在跑。", file=sys.stderr)
        return EXIT_ERROR
    return run_gate(pr, RealDeps(args.repo, args.pr), REVIEWS_DIR, spec,
                    os.environ.get(AUTHOR_ENV), args.checklist.read_text(encoding="utf-8"))


if __name__ == "__main__":
    sys.exit(main())
