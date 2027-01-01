#!/usr/bin/env python3
"""family_busy.py — 有沒有家人正在跟 kage 講話（verify_pr.sh 跑突變前讓路用）。

離開碼 0＝忙（stdout 印一行原因），1＝安靜，2＝用法錯。
「忙」＝以下任一：
  - <data_dir>/inflight/ 底下有 6 小時內開始的 *.json（有人的訊息還在處理，回覆還沒送出；
    更舊的當卡住殘留，不讓路）
  - <data_dir>/audit/raw/ 今天或昨天（UTC 檔名）的 jsonl 裡，最近 --window 秒內
    有 event_type=inbound（人傳進來的訊息；排程不會記 inbound）
讀不到、壞掉的行一律跳過：這是讓路的提示，不是閘門，判斷不了就當安靜。
"""

import argparse
import json
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path


def parse_ts(s):
    try:
        s = s.replace("Z", "+00:00")
        if "." in s:  # 奈秒 → 微秒（fromisoformat 只吃 6 位）
            head, rest = s.split(".", 1)
            frac, sep, tz = rest.partition("+")
            s = f"{head}.{frac[:6]}{sep}{tz}"
        dt = datetime.fromisoformat(s)
        return dt if dt.tzinfo else dt.replace(tzinfo=timezone.utc)
    except (ValueError, AttributeError):
        return None


STALE_INFLIGHT = timedelta(hours=6)


def _live_inflight(path: Path, now: datetime) -> bool:
    """這筆紀錄是不是還在處理中的訊息。started_at 讀不到就看檔案 mtime。"""
    started = None
    try:
        started = parse_ts(json.loads(path.read_text(encoding="utf-8")).get("started_at", ""))
    except (OSError, ValueError, AttributeError):
        pass
    if started is None:
        try:
            started = datetime.fromtimestamp(path.stat().st_mtime, tz=timezone.utc)
        except OSError:
            return False
    return now - started < STALE_INFLIGHT


def busy_reason(data_dir: Path, window_s: int, now: datetime):
    inflight = data_dir / "inflight"
    if inflight.is_dir() and any(_live_inflight(f, now) for f in inflight.glob("*.json")):
        return "inflight 有正在處理的訊息"
    since = now - timedelta(seconds=window_s)
    raw = data_dir / "audit" / "raw"
    for day in (now, now - timedelta(days=1)):
        f = raw / f"{day:%Y-%m-%d}.jsonl"
        try:
            lines = f.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            continue
        for line in reversed(lines):
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            if not isinstance(ev, dict) or ev.get("event_type") != "inbound":
                continue
            ts = parse_ts(ev.get("ts", ""))
            if ts and since <= ts <= now + timedelta(minutes=1):
                return f"{int((now - ts).total_seconds())} 秒前有人傳訊息"
    return None


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-dir", required=True)
    ap.add_argument("--window", type=int, default=600)
    a = ap.parse_args(argv)
    reason = busy_reason(Path(a.data_dir), a.window, datetime.now(timezone.utc))
    if reason:
        print(reason)
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
