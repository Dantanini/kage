#!/usr/bin/env python3
"""Group nightly service diagnostics by agent and deliver a single summary."""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.parse
import urllib.request
from dataclasses import dataclass
from datetime import datetime, time, timedelta
from pathlib import Path

DEFAULT_DATA_DIR = Path(os.environ.get("KAGE_DATA_DIR", str(Path.home() / "kage-data")))
TG_LIMIT = 4096
NIGHT_START = time(22, 0)
NIGHT_END = time(7, 30)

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


CHECKS = ["kage 紀錄（WARN／ERROR）", "日曆抓取", "記憶體（mem-watch）"]

# 門檻跟 mem_watch.py 一致（同一組環境變數）
GB_MB = 1024
SHMEM_WARN_MB = float(os.environ.get("MEMWATCH_SHMEM_WARN_GB", "4")) * GB_MB
AVAIL_WARN_MB = float(os.environ.get("MEMWATCH_AVAIL_WARN_GB", "2.5")) * GB_MB

CAL_ADVICE = "kage 已沿用上次資料；偶發可不管，整晚連續失敗再查網路或日曆金鑰"
MEM_SILENT = "mem-watch 整晚沒有紀錄（看門狗可能沒在跑）→ 建議：看 crontab 的 mem_watch 那行與 mem-watch/cron.log"


@dataclass(frozen=True)
class Rule:
    label: str
    advice: str
    patterns: tuple[str, ...]
    harmless: bool = False
    # 另外必須含其中之一才算（空＝不要求）：無害只限「逾時／連不上」那種，
    # 同一句訊息帶認證或協定錯誤時要報（codex review #344）
    requires: tuple[str, ...] = ()
    # 短暫的算無害、連續 TG_PERSIST_HOURS 小時以上才報（harmless 與 transient 互斥）
    transient: bool = False


# 順序＝比對順序，第一個符合的算數；other 一定放最後
RULES: dict[str, Rule] = {
    "codex_noise": Rule(
        "codex 背景查模型清單／額度逾時", "不影響回答，可忽略",
        ("failed to refresh available models", "model/list failed", "rateLimits/read failed"),
        harmless=True, requires=("timed out", "error sending request")),
    "dispatch_timeout": Rule(
        "排程回合逾時沒跑完", "看那個排程是不是太大；要結果就叫該 agent 重跑或拆小",
        ("dispatch failed",), requires=("timed out",)),  # 額度／上游／後端錯落到「其他」附原文
    "approval_denied": Rule(
        "工具權限請求沒人核准、被自動拒絕", "那件工作可能沒做完；確認要不要重跑",
        ("approval timed out", "auto-declining", "rejected by user")),
    "reply_lost": Rule(
        "排程回覆沒送出", "到該 agent 問一次結果，或重跑那個排程",
        ("cron reply lost", "cron reply send failed")),  # 後者＝10/30 起的字樣
    # 只收「連線／逾時」那種；同樣出自 update listener 的 TerminatedByOtherGetUpdates
    # （別的程式在用同一個 bot token）不是斷線，落到「其他」附原文
    "tg_network": Rule(
        "Telegram 短暫斷線", "kage 會自己重試；持續好幾小時就查網路",
        ("api.telegram.org", "update listener", "Telegram would not take it",
         "TG RetryAfter", "scratchpad edit failed"),  # 這兩行不帶網址（#348 審查）
        requires=("Network(", "error sending request", "timed out", "TimedOut", "RetryAfter",
                  "Retry after", "Bad Gateway", "Telegram would not take it"),
        transient=True),
    "memory_mirror": Rule(
        "記憶鏡像有來源沒有的內容、沒覆蓋", "看列出的檔要不要合回來源",
        ("memory mirror left copies that need review", "memory mirror left files alone")),
    "other": Rule("其他警告", "未分類；要的話請主 agent 查", ()),
}

TG_PERSIST_HOURS = 3   # 連續這麼久都有斷線紀錄才算「整晚持續」
SLOT = timedelta(minutes=30)  # 每格 30 分；有一格沒紀錄＝中間通過，連續段重算


def longest_run(times: list[datetime]) -> list[datetime]:
    """最長一段「每 30 分一格都有紀錄」的連續時間裡的那些紀錄時間。"""
    if not times:
        return []
    ts = sorted(times)
    origin = ts[0]
    slot = [int((t - origin) / SLOT) for t in ts]
    best, cur = (0, 0), 0
    for i in range(1, len(ts) + 1):
        if i == len(ts) or slot[i] - slot[i - 1] > 1:
            if ts[i - 1] - ts[cur] > ts[best[1]] - ts[best[0]]:  # 比實際時間，不比格數（#348 審查）
                best = (cur, i - 1)
            cur = i
    return ts[best[0]: best[1] + 1]


def persists(times: list[datetime]) -> bool:
    run = longest_run(times)
    return bool(run) and run[-1] - run[0] >= timedelta(hours=TG_PERSIST_HOURS) - SLOT


ANSI = re.compile(r"(?:\x1b|\\x1b)\[[0-9;]*m")
LEVEL = re.compile(r"\b(WARN|ERROR)\b")
AGENT_FIELD = re.compile(r'\bagent="?([^"\s]+)"?')
TRACE_THREAD = re.compile(r"trace=t(\d+)-")
CAL_NAME = re.compile(r'calendar="([^"]+)"')
SPAN = re.compile(r"\bturn\{[^}]*\}:\s*")
TS_PREFIX = re.compile(r"\S+Z\s+(?:WARN|ERROR)\s+")  # 含 codex stderr 裡再包一層的時間戳


def night_window(now: datetime) -> tuple[datetime, datetime]:
    """今天 07:30 往前到昨天 22:00（07:30 之後補跑，看的還是同一晚）。"""
    end = datetime.combine(now.date(), NIGHT_END)
    start = datetime.combine(now.date() - timedelta(days=1), NIGHT_START)
    return start, end


def read_journal(start: datetime, end: datetime) -> list[dict]:
    fmt = "%Y-%m-%d %H:%M:%S"
    p = subprocess.run(
        ["journalctl", "-u", "kage", "--since", start.strftime(fmt), "--until", end.strftime(fmt),
         "-o", "json", "--no-pager"],
        capture_output=True, text=True, timeout=120)
    if p.returncode != 0:
        raise RuntimeError(f"journalctl 失敗（exit {p.returncode}）：{p.stderr.strip()[:200]}")
    out = []
    for line in p.stdout.splitlines():
        try:
            out.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return out


def _message(rec: dict) -> str:
    m = rec.get("MESSAGE", "")
    if isinstance(m, list):  # journald 對非 UTF-8 訊息給位元組陣列
        m = bytes(m).decode("utf-8", "replace")
    return ANSI.sub("", str(m))


def _when(rec: dict) -> datetime | None:
    try:
        return datetime.fromtimestamp(int(rec["__REALTIME_TIMESTAMP"]) / 1_000_000)
    except (KeyError, ValueError, TypeError):
        return None


def load_threads(data_dir: Path) -> dict[str, str]:
    try:
        import yaml
        cfg = yaml.safe_load((data_dir / "config.yaml").read_text(encoding="utf-8"))
        return {str(a["thread_id"]): a["name"] for a in cfg.get("agents", []) if "thread_id" in a}
    except Exception:  # noqa: BLE001 — 對不到就歸「kage 本體」，不讓整份摘要失敗
        return {}


def classify(msg: str) -> str:
    for key, rule in RULES.items():
        if any(p in msg for p in rule.patterns) and (
                not rule.requires or any(r in msg for r in rule.requires)):
            return key
    return "other"


def agent_of(msg: str, threads: dict[str, str]) -> str:
    m = AGENT_FIELD.search(msg)
    if m:
        return m.group(1)
    t = TRACE_THREAD.search(msg)
    if t and t.group(1) in threads:
        return threads[t.group(1)]
    return "kage 本體"


def _hm(d: datetime) -> str:
    return d.strftime("%H:%M")


def _span(times: list[datetime]) -> str:
    a, b = min(times), max(times)
    return _hm(a) if a == b else f"{_hm(a)}–{_hm(b)}"


def scan_journal(records: list[dict], start: datetime, end: datetime, threads: dict[str, str]):
    """回傳 (問題行, 日曆問題行, 略過的無害筆數 {類別標籤: 筆數})。"""
    groups: dict[tuple[str, str], list] = {}
    cals: dict[str, list[datetime]] = {}
    harmless: dict[str, int] = {}
    transient: dict[str, list] = {}
    for rec in records:
        when = _when(rec)
        if when is None or not (start <= when <= end):
            continue
        msg = _message(rec)
        if not LEVEL.search(msg):
            continue
        if "kage::calendar" in msg and "refresh failed" in msg:
            c = CAL_NAME.search(msg)
            cals.setdefault(c.group(1) if c else "?", []).append(when)
            continue
        key = classify(msg)
        if RULES[key].harmless:
            harmless[RULES[key].label] = harmless.get(RULES[key].label, 0) + 1
            continue
        if RULES[key].transient:  # 整晚一起看才知道是不是短暫的；不分 agent
            transient.setdefault(key, []).append((when, msg))
            continue
        groups.setdefault((agent_of(msg, threads), key), []).append((when, msg))
    for key, items in transient.items():
        if persists([t for t, _ in items]):
            groups[("kage 本體", key)] = items
        else:
            harmless[RULES[key].label] = harmless.get(RULES[key].label, 0) + len(items)
    lines = []
    for (agent, key), items in sorted(groups.items(), key=lambda kv: min(t for t, _ in kv[1])):
        rule = RULES[key]
        times = [t for t, _ in items]
        extra = ""
        if RULES[key].transient:
            run = longest_run(times)
            extra = f"：持續約 {(run[-1] - run[0] + SLOT) / timedelta(hours=1):.1f} 小時"
        if key == "other":
            sample = SPAN.sub("", TS_PREFIX.sub("", items[0][1])).strip()
            extra = f"：{sample[:140]}"
        lines.append(f"- {agent}：{rule.label}{extra} ×{len(items)}（{_span(times)}）→ 建議：{rule.advice}")
    cal_lines = [f"- {name}：抓取失敗 ×{len(ts)}（{_span(ts)}）→ 建議：{CAL_ADVICE}"
                 for name, ts in sorted(cals.items())]
    return lines, cal_lines, harmless


def scan_memory(data_dir: Path, start: datetime, end: datetime) -> list[str]:
    hist = data_dir / "mem-watch" / "history.csv"
    rows = []
    try:
        for line in hist.read_text(encoding="utf-8").splitlines()[1:]:
            parts = line.split(",")
            try:
                when = datetime.strptime(parts[0], "%Y-%m-%d %H:%M")
            except (ValueError, IndexError):
                continue
            if start <= when <= end:
                rows.append((when, parts))
    except OSError:
        pass
    if not rows:
        return [f"- {MEM_SILENT}"]
    bad = []
    for when, p in rows:
        try:
            avail, shmem = float(p[1]), float(p[2])
        except (ValueError, IndexError):
            continue
        desk = float(p[3]) if len(p) > 3 and p[3] else None
        if avail < AVAIL_WARN_MB or shmem > SHMEM_WARN_MB:
            bad.append((when, avail, shmem, desk))
    if not bad:
        return []
    worst = min(bad, key=lambda b: b[1])
    when, avail, shmem, desk = worst
    if desk is not None and shmem and desk >= shmem * 0.5:
        advice = "多半是桌面圖形在漏：方便時登出桌面或重開機"
    else:
        advice = "不是桌面占的大宗，要查是誰就請主 agent 查"
    times = [b[0] for b in bad]
    return [f"- 記憶體超過門檻 {len(bad)} 次（{_span(times)}；最低可用 {avail / GB_MB:.1f}GB @ {_hm(when)}，"
            f"共享記憶體 {shmem / GB_MB:.1f}GB）→ 建議：{advice}"]


def compose(start: datetime, end: datetime, sections: list[tuple[str, list[str]]],
            harmless: dict[str, int]) -> str:
    span = f"{start:%m/%d %H:%M}–{end:%m/%d %H:%M}"
    bad = [(name, lines) for name, lines in sections if lines]
    kinds = "、".join(f"{label} {n} 筆" for label, n in harmless.items())
    tail = f"（另略過已知無害紀錄 {sum(harmless.values())} 筆：{kinds}）" if harmless else ""
    if not bad:
        return f"🌙 夜間檢查 {len(sections)} 項都沒問題（{span}）{tail}"
    out = [f"🌙 夜間檢查（{span}）：{len(sections)} 項，{len(bad)} 項有問題"]
    for name, lines in sections:
        if lines:
            out.append(f"【{name}】")
            out.extend(lines)
        else:
            out.append(f"【{name}】沒問題")
    if tail:
        out.append(tail)
    out.append("處理與否由你決定。")
    text = "\n".join(out)
    if len(text) > TG_LIMIT:  # 只發一則：太長就截，不拆
        cut = "\n…（其餘略，詳見 journalctl -u kage）"
        text = text[: TG_LIMIT - len(cut)] + cut
    return text


def post_to_supervisor(data_dir: Path, text: str) -> None:
    import yaml
    cfg = yaml.safe_load((data_dir / "config.yaml").read_text(encoding="utf-8"))
    chat_id = int(cfg["roles"]["owner"]["chat_id"])
    thread = next(a["thread_id"] for a in cfg["agents"] if a.get("name") == main_agent_name(data_dir))
    token = os.environ.get("TELEGRAM_BOT_TOKEN", "")
    env = data_dir / ".env"
    if not token and env.exists():
        for line in env.read_text(encoding="utf-8").splitlines():
            k, _, v = line.strip().partition("=")
            if k.strip() == "TELEGRAM_BOT_TOKEN":
                token = v.strip().strip('"')
    if not token:
        raise RuntimeError("找不到 TELEGRAM_BOT_TOKEN")
    data = urllib.parse.urlencode({"chat_id": chat_id, "message_thread_id": int(thread),
                                   "text": text}).encode()
    with urllib.request.urlopen(f"https://api.telegram.org/bot{token}/sendMessage",
                                data=data, timeout=20) as r:
        if r.status != 200:
            raise RuntimeError(f"TG HTTP {r.status}")


def build(data_dir: Path, now: datetime, journal) -> str:
    start, end = night_window(now)
    try:
        records = journal(start, end)
        lines, cal_lines, harmless = scan_journal(records, start, end, load_threads(data_dir))
    except Exception as e:  # noqa: BLE001 — 讀不到 journal 是問題，不是「沒問題」
        lines = [f"- 讀不到 kage 紀錄：{str(e)[:200]} → 建議：手動跑 journalctl -u kage 看看"]
        cal_lines = ["- 讀不到 kage 紀錄，日曆這項沒查 → 建議：同上"]
        harmless = {}
    sections = list(zip(CHECKS, [lines, cal_lines, scan_memory(data_dir, start, end)]))
    return compose(start, end, sections, harmless)


def main(argv: list[str], *, now: datetime | None = None, journal=read_journal, send=None) -> int:
    ap = argparse.ArgumentParser(description="夜間檢查，只發一則到總管 topic")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--data-dir", default=str(DEFAULT_DATA_DIR))
    args = ap.parse_args(argv)
    data_dir = Path(args.data_dir)
    text = build(data_dir, now or datetime.now(), journal)
    if args.dry_run:
        print(text)
        return 0
    if send is None:
        def send(t: str) -> None:
            post_to_supervisor(data_dir, t)
    try:
        send(text)
    except Exception as e:  # noqa: BLE001
        print(f"送出失敗：{type(e).__name__}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
