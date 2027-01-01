#!/usr/bin/env python3
"""夜間 PR reviewer v1 — 開到 develop 的 kage PR，由「另一家」模型照 kage 清單審。

流程（每支 OPEN PR，head sha 沒審過才做）：
  1. 暫存 worktree 檢出 PR head（detached），跑 `cargo test`（共用主 checkout 的
     debug target；絕不編 release）＋`pytest`，記離開碼——CI 只跑 pytest。
  2. 看 commit 訊息的 trailer 判作者是哪家（Claude → codex 審；Codex/ChatGPT →
     claude 審）。看不出、或兩家都有 → 不審，訊息裡明說，不靜默挑一家。
  3. 審查模型（唯讀）照清單回 JSON 問題清單。
  4. 驗證兩層：①引用的檔案必須在這支 PR 的改動裡 ②另起一次模型，逐條重讀
     程式碼判 CONFIRMED／REJECTED。只發確認過的。
  5. 結果貼到總管 topic。輸出解析失敗＝明說失敗，不當成「沒問題」。
     送出成功才記這個 sha；送失敗下次重來。
  6. 審查本身失敗（模型錯誤、輸出解析不了）照樣發，但不記已審、隔晚重試；
     同一個 commit 連敗 2 次才記（state.json 的 "_failures" 計數），免得每晚重發。

另有 --baseline：把現在開著的 PR 以目前 head 記成已審（不測、不叫模型、不發），
--before 只取建立時間早於它的（沒寫時區＝台北）。

不 merge、不留 PR 留言、不排程：要定時跑由 owner 決定怎麼排。

用法:
  python3 scripts/pr_review.py --dry-run          # 只印，不發、不記
  python3 scripts/pr_review.py [--pr 316]
  python3 scripts/pr_review.py --baseline [--before 2026-10-25T09:00] [--dry-run]
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import re
import subprocess
import sys
import tempfile
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Callable

REPO_SLUG = os.environ.get("KAGE_REPO_SLUG") or os.environ.get("GITHUB_REPOSITORY", "")
BASE = "develop"
DATA_DIR = Path(os.environ.get("KAGE_DATA_DIR", str(Path.home() / "kage-data")))
STATE_DIR = DATA_DIR / "pr-review"
DEFAULT_CHECKLIST = DATA_DIR / "kokoro" / "skills" / "kage-pr-checklist" / "SKILL.md"
TG_LIMIT = 4000
DIFF_LIMIT = 150_000
CARGO_TIMEOUT = 45 * 60
PYTEST_TIMEOUT = 15 * 60
MODEL_TIMEOUT = 20 * 60
TAIPEI = timezone(timedelta(hours=8))
FAILURES_KEY = "_failures"   # state.json 裡的連敗計數：{"PR號": {"sha": …, "count": n}}
MAX_FAILURES = 2             # 同一個 commit 審查失敗幾次後記已審、不再重試
REASON_MAX_LINES = 3         # 故意的行為旁那段理由註解，每處最多幾行（同 .claude/CLAUDE.md）
MISSING_REASON = "缺理由註解"  # 這類條目的 summary 開頭；不是「會出錯」，閘門一律不擋

def main_agent_name(data_dir: Path) -> str:
    """設定檔裡的主 agent：routing.supervisor_agent，沒設就用 routing.fallback_agent。
    讀不到就報錯，不猜名字。只用標準函式庫（regex），不依賴 yaml 套件。"""
    cfg = data_dir / "config.yaml"
    try:
        text = cfg.read_text(encoding="utf-8")
    except OSError as e:
        raise RuntimeError(f"讀不到 {cfg}，無法決定主 agent：{e}") from e
    block = re.search(r"^routing:[ \t]*(?:#.*)?\n((?:[ \t]+.*\n|[ \t]*\n|[ \t]*#.*\n)*)",
                      text + "\n", re.M)
    found: dict[str, str] = {}
    for key in ("supervisor_agent", "fallback_agent"):
        m = re.search(rf"^[ \t]+{key}:[ \t]*(?:\"([^\"]*)\"|'([^']*)'|([^\s#][^#\n]*?))[ \t]*(?:#.*)?$",
                      block.group(1) if block else "", re.M)
        if m:
            value = next(g for g in m.groups() if g is not None).strip()
            if value and value not in ("null", "~"):
                found[key] = value
    name = found.get("supervisor_agent") or found.get("fallback_agent")
    if not name:
        raise RuntimeError(f"{cfg} 的 routing 沒有 supervisor_agent 也沒有 fallback_agent，無法決定主 agent")
    return name


# ── 廠商（窮盡表；新增一家必須三張表一起補，測試會擋）──────────────────
VENDORS = ("claude", "codex")
REVIEWER_FOR = {"claude": "codex", "codex": "claude"}

_AUTHOR_PATTERNS = {
    "claude": re.compile(r"co-authored-by:\s*claude|generated with \[claude code\]", re.I),
    "codex": re.compile(r"co-authored-by:\s*(codex|chatgpt|openai)|generated with (codex|chatgpt)", re.I),
}


def _codex_cmd(wt: Path, out: Path) -> list[str]:
    return ["codex", "exec", "-s", "read-only", "-C", str(wt), "--ephemeral",
            "--skip-git-repo-check", "-o", str(out), "-"]


def _claude_cmd(wt: Path, out: Path) -> list[str]:
    return ["claude", "--print", "--output-format", "text",
            "--permission-mode", "default", "--allowedTools", "Read,Grep,Glob"]


MODEL_COMMANDS: dict[str, Callable[[Path, Path], list[str]]] = {
    "codex": _codex_cmd,
    "claude": _claude_cmd,
}


def detect_author_vendor(commit_text: str) -> tuple[str | None, str]:
    hits = [v for v in VENDORS if _AUTHOR_PATTERNS[v].search(commit_text)]
    if len(hits) == 1:
        return hits[0], f"commit trailer 是 {hits[0]}"
    if not hits:
        return None, "commit 看不出是哪家模型寫的"
    return None, "commit 裡兩家都有（" + "、".join(hits) + "）"


def needs_review(state: dict, pr: dict) -> bool:
    return state.get(str(pr["number"])) != pr["headRefOid"]


# ── 解析 ───────────────────────────────────────────────────────────

def _extract_json(text: str):
    fenced = re.findall(r"```(?:json)?\s*(\{.*?\})\s*```", text, re.S)
    candidates = fenced + [text[text.find("{"): text.rfind("}") + 1]] if "{" in text else fenced
    for c in candidates:
        try:
            return json.loads(c)
        except (ValueError, TypeError):
            continue
    return None


def parse_findings(text: str) -> list[dict] | None:
    data = _extract_json(text or "")
    if not isinstance(data, dict) or not isinstance(data.get("findings"), list):
        return None
    out = []
    for f in data["findings"]:
        if not isinstance(f, dict) or not f.get("file") or not f.get("summary"):
            continue
        out.append({
            "file": str(f["file"]),
            "line": f.get("line"),
            "summary": str(f["summary"]),
            "scenario": str(f.get("scenario", "")),
        })
    return out


def mechanical_filter(findings: list[dict], changed: list[str]) -> tuple[list[dict], list[dict]]:
    changed_set = set(changed)
    kept = [f for f in findings if f["file"] in changed_set]
    dropped = [f for f in findings if f["file"] not in changed_set]
    return kept, dropped


def parse_verdicts(text: str, n: int) -> list[bool] | None:
    data = _extract_json(text or "")
    if not isinstance(data, dict) or not isinstance(data.get("verdicts"), list):
        return None
    out = [False] * n
    for v in data["verdicts"]:
        if not isinstance(v, dict):
            continue
        i = v.get("index")
        if isinstance(i, int) and 0 <= i < n and str(v.get("verdict", "")).upper() == "CONFIRMED":
            out[i] = True
    return out


# ── 提示詞 ─────────────────────────────────────────────────────────

def deliberate_behaviour_rule() -> str:
    """審查清單固定帶的一條：看起來像 bug 的故意行為，旁邊要有理由註解。"""
    return f"""故意的設計：看起來像 bug、其實是故意的行為（跳過、不重試、不擋、刻意不做），規則是在那段程式旁用註解寫
為什麼這樣——兩三行、每處最多 {REASON_MAX_LINES} 行、只講功能上的理由。審的時候：
- 旁邊有這種理由註解：把理由當成前提，不要只因為「看起來像漏做」就報；照理由寫的情境仍然會出錯才報。
- 這支 PR 新增或改到這類行為、旁邊卻沒有理由註解：報一條，summary 以「{MISSING_REASON}：」開頭，
  scenario 寫哪個行為會被誤認成 bug。這一類只是缺註解、不算會出錯，不會擋下 PR。"""


def review_prompt(pr: dict, checklist: str, diff: str) -> str:
    if len(diff) > DIFF_LIMIT:
        diff = diff[:DIFF_LIMIT] + "\n…（diff 太長，後段截掉；需要時自己讀檔）"
    return f"""你是 kage 的 code reviewer。工作目錄是 PR #{pr['number']}「{pr.get('title', '')}」的 head，唯讀。
照下面的 kage PR 清單審這支 PR 對 develop 的改動，只找「真的會出錯」的問題（正確性、漏接呼叫點、
清單裡寫過的坑），不要風格建議。每一條都要指出檔案（repo 相對路徑，必須是這支 PR 改到的檔）與行號，
並寫出具體的失敗情境。找不到就回空清單。

{deliberate_behaviour_rule()}

只回一個 JSON，不要別的字：
{{"findings": [{{"file": "src/x.rs", "line": 12, "summary": "一句話說問題", "scenario": "什麼輸入→什麼錯"}}]}}

=== kage PR 清單 ===
{checklist}

=== diff（develop...head）===
{diff}
"""


def verify_prompt(pr: dict, findings: list[dict]) -> str:
    items = "\n".join(
        f"[{i}] {f['file']}:{f.get('line')} — {f['summary']}｜情境：{f['scenario']}"
        for i, f in enumerate(findings)
    )
    return f"""VERIFY：下面是別人對 PR #{pr['number']} 提出的問題。工作目錄是這支 PR 的 head，唯讀。
逐條重新讀程式碼、試著推翻它：只有你自己確認情境真的會發生才判 CONFIRMED，否則 REJECTED。
summary 以「{MISSING_REASON}：」開頭的條目不是在說會出錯：那段行為確實是這支 PR 新增或改到的、
看起來像漏做、而且旁邊沒有寫理由的註解，就判 CONFIRMED；旁邊其實有理由、或不是這支 PR 動到的，判 REJECTED。

{items}

只回一個 JSON：{{"verdicts": [{{"index": 0, "verdict": "CONFIRMED", "reason": "一句話"}}]}}
"""


# ── 一支 PR ────────────────────────────────────────────────────────

def review_pr(pr: dict, deps, checklist: str) -> dict:
    result: dict = {"tests": None, "author": None, "author_why": "", "reviewer": None,
                    "status": "", "confirmed": [], "rejected": 0, "outside": 0}
    wt = deps.prepare_worktree(pr)
    try:
        result["tests"] = deps.run_tests(wt)
        author, why = detect_author_vendor(deps.commit_text(wt))
        result["author"], result["author_why"] = author, why
        if author is None:
            result["status"] = "unreviewed"
            return result
        reviewer = REVIEWER_FOR[author]
        result["reviewer"] = reviewer
        changed = deps.changed_files(wt)
        try:
            raw = deps.ask_model(reviewer, review_prompt(pr, checklist, deps.diff(wt)), wt)
        except Exception as e:  # noqa: BLE001 — 失敗要寫進訊息，不中斷整批
            result["status"] = f"model_error:{e}"
            return result
        findings = parse_findings(raw)
        if findings is None:
            result["status"] = "review_unparseable"
            return result
        kept, outside = mechanical_filter(findings, changed)
        result["outside"] = len(outside)
        if not kept:
            result["status"] = "ok"
            return result
        try:
            vraw = deps.ask_model(reviewer, verify_prompt(pr, kept), wt)
        except Exception as e:  # noqa: BLE001
            result["status"] = f"verify_error:{e}"
            result["unverified"] = len(kept)
            return result
        verdicts = parse_verdicts(vraw, len(kept))
        if verdicts is None:
            result["status"] = "verify_unparseable"
            result["unverified"] = len(kept)
            return result
        result["confirmed"] = [f for f, ok in zip(kept, verdicts) if ok]
        result["rejected"] = len(kept) - len(result["confirmed"])
        result["status"] = "ok"
        return result
    finally:
        deps.cleanup(wt)


def _test_line(name: str, code) -> str:
    if code is None:
        return f"{name}：沒跑"
    if isinstance(code, str):
        return f"{name}：失敗（{code}）"
    return f"{name}：通過" if code == 0 else f"{name}：失敗（exit {code}）"


def compose_message(pr: dict, result: dict) -> str:
    sha = pr["headRefOid"][:7]
    tests = result.get("tests") or {}
    lines = [f"🔎 夜間審查 PR #{pr['number']}（{sha}）{pr.get('title', '')}",
             _test_line("cargo test", tests.get("cargo")),
             _test_line("pytest", tests.get("pytest"))]
    tail = (tests.get("cargo_tail") or "").strip()
    if tests.get("cargo") not in (0, None) and tail:
        lines.append("cargo 失敗處：" + tail[-600:])
    status = result.get("status", "")
    reviewer = result.get("reviewer")
    if status == "unreviewed":
        lines.append(f"未審：{result.get('author_why')}，不知道該交給哪一家。")
    elif status.startswith("model_error:"):
        lines.append(f"審查失敗（{reviewer}）：{status.split(':', 1)[1][:200]}")
    elif status == "review_unparseable":
        lines.append(f"審查輸出解析失敗（{reviewer}）：結果不明，不是沒問題。")
    elif status in ("verify_unparseable",) or status.startswith("verify_error:"):
        lines.append(f"驗證失敗（{reviewer}）：{result.get('unverified', 0)} 條待驗證的問題沒發，結果不明。")
    else:
        confirmed = result.get("confirmed") or []
        if not confirmed:
            lines.append(f"審查（{reviewer}）：沒有確認的問題。")
        else:
            lines.append(f"審查（{reviewer}）：{len(confirmed)} 條確認過的問題")
        for i, f in enumerate(confirmed, 1):
            item = f"{i}. {f['file']}:{f.get('line')} — {f['summary']}"
            if f.get("scenario"):
                item += f"｜{f['scenario']}"
            lines.append(item[:700])
        extra = []
        if result.get("rejected"):
            extra.append(f"{result['rejected']} 條驗證後否決")
        if result.get("outside"):
            extra.append(f"{result['outside']} 條指到 PR 沒改的檔，丟掉")
        if extra:
            lines.append("（另 " + "、".join(extra) + "）")
    lines.append("merge 仍由你決定。")
    msg = "\n".join(lines)
    if len(msg) > TG_LIMIT:
        msg = msg[: TG_LIMIT - 20] + "\n…（太長，截斷）"
    return msg


# ── 主迴圈 ─────────────────────────────────────────────────────────

def _load_state(path: Path) -> dict:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}


def _save_state(path: Path, state: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, ensure_ascii=False, indent=1), encoding="utf-8")
    os.replace(tmp, path)


def is_review_failure(result: dict) -> bool:
    """審查這一步本身壞掉（不是審出問題）：重跑可能就好，所以不記已審。
    「看不出作者」是確定的結果，重跑也一樣，不算失敗。"""
    status = result.get("status", "")
    return (status.startswith("model_error:") or status.startswith("verify_error:")
            or status.endswith("_unparseable"))


def run_once(prs: list[dict], deps, state_path: Path, checklist: str,
             post: Callable[[str], None], dry_run: bool) -> int:
    state = _load_state(state_path)
    done = 0
    for pr in prs:
        if not needs_review(state, pr):
            continue
        key, sha = str(pr["number"]), pr["headRefOid"]
        result = review_pr(pr, deps, checklist)
        msg = compose_message(pr, result)
        failed = is_review_failure(result)
        count = 0
        if failed:
            prev = state.get(FAILURES_KEY, {}).get(key) or {}
            count = (prev.get("count", 0) if prev.get("sha") == sha else 0) + 1
            msg += ("\n同一個 commit 已連續失敗 2 次，不再重試；有新 commit 才會再審。"
                    if count >= MAX_FAILURES else "\n審查沒完成，明晚重試。")
        if dry_run:
            print(msg + "\n")
            continue
        try:
            post(msg)
        except Exception as e:  # noqa: BLE001 — 沒送到就不記，下次重審
            print(f"PR #{pr['number']} 送出失敗：{type(e).__name__}", file=sys.stderr)
            continue
        failures = state.setdefault(FAILURES_KEY, {})
        if failed and count < MAX_FAILURES:
            failures[key] = {"sha": sha, "count": count}
        else:
            failures.pop(key, None)
            state[key] = sha
        if not failures:
            state.pop(FAILURES_KEY)
        _save_state(state_path, state)
        done += 1
    return done


def parse_before(text: str) -> datetime:
    """--before 的時間：ISO 8601；沒寫時區＝台北。"""
    t = text.strip().replace("Z", "+00:00")
    try:
        dt = datetime.fromisoformat(t)
    except ValueError as e:
        raise ValueError(f"看不懂的時間：{text}（用 2026-10-25T09:00）") from e
    return dt if dt.tzinfo else dt.replace(tzinfo=TAIPEI)


def baseline(prs: list[dict], state_path: Path, before: datetime | None, dry_run: bool) -> list[int]:
    """把這些 OPEN PR 以目前 head 記成已審：不測、不叫模型、不發。
    before 有給就只取建立時間早於它的。回傳記了哪些 PR 號。"""
    picked = []
    for pr in sorted(prs, key=lambda p: p["number"]):
        if before is not None:
            created = parse_before(pr["createdAt"])
            if created >= before:
                continue
        picked.append(pr)
    for pr in picked:
        print(f"{'（試跑）' if dry_run else ''}標已審 #{pr['number']} {pr['headRefOid'][:7]} {pr.get('title', '')}")
    if not dry_run and picked:
        state = _load_state(state_path)
        for pr in picked:
            state[str(pr["number"])] = pr["headRefOid"]
            state.get(FAILURES_KEY, {}).pop(str(pr["number"]), None)
        if not state.get(FAILURES_KEY, True):
            state.pop(FAILURES_KEY)
        _save_state(state_path, state)
    return [pr["number"] for pr in picked]


# ── 真的依賴 ───────────────────────────────────────────────────────

def test_commands(wt: Path, repo: Path) -> list[dict]:
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(repo / "target")
    return [
        {"name": "cargo", "cmd": ["cargo", "test"], "env": env, "timeout": CARGO_TIMEOUT},
        {"name": "pytest", "cmd": [sys.executable, "-m", "pytest", "tests/", "-q"],
         "env": dict(os.environ), "timeout": PYTEST_TIMEOUT},
    ]


class RealDeps:
    def __init__(self, repo: Path):
        self.repo = repo

    def _git(self, *args, cwd: Path | None = None) -> str:
        return subprocess.run(["git", *args], cwd=cwd or self.repo, check=True,
                              capture_output=True, text=True).stdout

    def prepare_worktree(self, pr: dict) -> Path:
        self._git("fetch", "-q", "origin", BASE, pr["headRefOid"])
        wt = STATE_DIR / "wt" / f"pr-{pr['number']}"
        if wt.exists():
            self._git("worktree", "remove", "--force", str(wt))
        wt.parent.mkdir(parents=True, exist_ok=True)
        self._git("worktree", "add", "--detach", str(wt), pr["headRefOid"])
        return wt

    def cleanup(self, wt: Path) -> None:
        subprocess.run(["git", "worktree", "remove", "--force", str(wt)],
                       cwd=self.repo, capture_output=True)

    def commit_text(self, wt: Path) -> str:
        return self._git("log", "--format=%an%n%B", f"origin/{BASE}..HEAD", cwd=wt)

    def changed_files(self, wt: Path) -> list[str]:
        return [l for l in self._git("diff", "--name-only", f"origin/{BASE}...HEAD", cwd=wt).splitlines() if l]

    def diff(self, wt: Path) -> str:
        return self._git("diff", f"origin/{BASE}...HEAD", cwd=wt)

    def run_tests(self, wt: Path) -> dict:
        out: dict = {}
        for t in test_commands(wt, self.repo):
            try:
                p = subprocess.run(t["cmd"], cwd=wt, env=t["env"], timeout=t["timeout"],
                                   capture_output=True, text=True)
                out[t["name"]] = p.returncode
                if t["name"] == "cargo" and p.returncode != 0:
                    keep = [l for l in (p.stdout + p.stderr).splitlines()
                            if "FAILED" in l or "panicked" in l or l.startswith("error")]
                    out["cargo_tail"] = "\n".join(keep[-8:])
            except subprocess.TimeoutExpired:
                out[t["name"]] = f"逾時 {t['timeout'] // 60} 分"
        return out

    def ask_model(self, vendor: str, prompt: str, wt: Path) -> str:
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "last.txt"
            cmd = MODEL_COMMANDS[vendor](wt, out)
            p = subprocess.run(cmd, cwd=wt, input=prompt, capture_output=True, text=True,
                               timeout=MODEL_TIMEOUT)
            if p.returncode != 0:
                raise RuntimeError(f"{cmd[0]} exit {p.returncode}: {(p.stderr or p.stdout)[-200:]}")
            return out.read_text(encoding="utf-8") if out.exists() else p.stdout


def list_open_prs(only: int | None) -> list[dict]:
    raw = subprocess.run(
        ["gh", "pr", "list", "--repo", REPO_SLUG, "--base", BASE, "--state", "open",
         "--json", "number,headRefOid,title,url,createdAt", "--limit", "50"],
        check=True, capture_output=True, text=True).stdout
    prs = sorted(json.loads(raw), key=lambda p: p["number"])
    return [p for p in prs if only is None or p["number"] == only]


def load_target(config_path: Path) -> tuple[int, int]:
    import yaml
    cfg = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    chat_id = int(cfg["roles"]["owner"]["chat_id"])
    main_agent = main_agent_name(config_path.parent)
    thread = next(a["thread_id"] for a in cfg["agents"] if a.get("name") == main_agent)
    return chat_id, int(thread)


def _load_token() -> str:
    """TELEGRAM_BOT_TOKEN：先看環境變數，再看 <data_dir>/.env（同 kage 本體）。"""
    tok = os.environ.get("TELEGRAM_BOT_TOKEN", "")
    env = DATA_DIR / ".env"
    if not tok and env.exists():
        for line in env.read_text(encoding="utf-8").splitlines():
            k, _, v = line.strip().partition("=")
            if k.strip() == "TELEGRAM_BOT_TOKEN":
                tok = v.strip().strip('"')
    if not tok:
        raise SystemExit("找不到 TELEGRAM_BOT_TOKEN")
    return tok


def make_poster(token: str, chat_id: int, thread_id: int) -> Callable[[str], None]:
    def post(text: str) -> None:
        data = json.dumps({"chat_id": chat_id, "message_thread_id": thread_id,
                           "text": text, "disable_web_page_preview": True}).encode()
        req = urllib.request.Request(f"https://api.telegram.org/bot{token}/sendMessage",
                                     data=data, headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=15) as r:
            body = json.loads(r.read().decode())
            if not body.get("ok"):
                raise RuntimeError("Telegram rejected notification")
    return post


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--dry-run", action="store_true", help="只印，不發到 TG、不記錄")
    ap.add_argument("--pr", type=int, help="只看這一支")
    ap.add_argument("--repo", type=Path, default=Path(__file__).resolve().parent.parent)
    ap.add_argument("--checklist", type=Path, default=DEFAULT_CHECKLIST)
    ap.add_argument("--baseline", action="store_true",
                    help="把現在開著的 PR 以目前 head 記成已審（不測、不叫模型、不發）")
    ap.add_argument("--before", help="配 --baseline：只取建立時間早於它的（ISO，沒寫時區＝台北）")
    args = ap.parse_args(argv)
    before = None
    if args.before is not None:
        if not args.baseline:
            ap.error("--before 只能配 --baseline")
        try:
            before = parse_before(args.before)
        except ValueError as e:
            ap.error(str(e))

    # --baseline 不審、不讀清單 → 只有真的要審才要求清單在。
    if not args.baseline and not args.checklist.exists():
        raise SystemExit(f"找不到審查清單：{args.checklist}")
    STATE_DIR.mkdir(parents=True, exist_ok=True)
    lock = open(STATE_DIR / "lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("另一個 pr_review 正在跑，跳過")
        return 0

    if args.baseline:
        marked = baseline(list_open_prs(args.pr), STATE_DIR / "state.json", before, args.dry_run)
        print(f"標已審 {len(marked)} 支")
        return 0

    post: Callable[[str], None]
    if args.dry_run:
        post = print
    else:
        chat_id, thread = load_target(DATA_DIR / "config.yaml")
        post = make_poster(_load_token(), chat_id, thread)
    n = run_once(list_open_prs(args.pr), RealDeps(args.repo), STATE_DIR / "state.json",
                 args.checklist.read_text(encoding="utf-8"), post, args.dry_run)
    print(f"發出 {n} 則")
    return 0


if __name__ == "__main__":
    sys.exit(main())
