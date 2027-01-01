"""scripts/family_busy.py — verify_pr.sh 跑突變前「有沒有家人在講話」的判斷。"""

import importlib.util
import json
import subprocess
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(__file__).parent.parent
SCRIPT = ROOT / "scripts" / "family_busy.py"
spec = importlib.util.spec_from_file_location("family_busy", SCRIPT)
fb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fb)

NOW = datetime(2026, 10, 25, 12, 0, 0, tzinfo=timezone.utc)


def ns(dt):
    """audit raw 的真實格式：奈秒 9 位＋Z。"""
    return dt.strftime("%Y-%m-%dT%H:%M:%S.%f") + "123Z"


def write(tmp_path, day, events):
    raw = tmp_path / "audit" / "raw"
    raw.mkdir(parents=True, exist_ok=True)
    (raw / f"{day}.jsonl").write_text("".join(json.dumps(e) + "\n" for e in events))


def test_recent_inbound_with_nanosecond_timestamp_is_busy(tmp_path):
    write(tmp_path, "2026-10-25", [{"ts": ns(NOW - timedelta(seconds=90)), "event_type": "inbound"}])
    assert "90 秒前" in fb.busy_reason(tmp_path, 600, NOW)


def test_inbound_older_than_the_window_is_quiet(tmp_path):
    write(tmp_path, "2026-10-25", [{"ts": ns(NOW - timedelta(seconds=601)), "event_type": "inbound"}])
    assert fb.busy_reason(tmp_path, 600, NOW) is None


def test_only_inbound_counts_not_cron_dispatch_or_replies(tmp_path):
    t = ns(NOW - timedelta(seconds=30))
    write(tmp_path, "2026-10-25", [
        {"ts": t, "event_type": "dispatch", "source_role": "cron"},
        {"ts": t, "event_type": "reply", "source_role": "owner"},
    ])
    assert fb.busy_reason(tmp_path, 600, NOW) is None


def test_just_after_utc_midnight_reads_yesterdays_file(tmp_path):
    now = datetime(2026, 10, 26, 0, 3, tzinfo=timezone.utc)
    write(tmp_path, "2026-10-25", [{"ts": ns(now - timedelta(minutes=5)), "event_type": "inbound"}])
    assert fb.busy_reason(tmp_path, 600, now) is not None


def test_malformed_lines_are_skipped(tmp_path):
    raw = tmp_path / "audit" / "raw"
    raw.mkdir(parents=True)
    good = json.dumps({"ts": ns(NOW - timedelta(seconds=10)), "event_type": "inbound"})
    (raw / "2026-10-25.jsonl").write_text(good + "\n{ broken\n[1,2]\n" + '{"ts":"garbage","event_type":"inbound"}\n')
    assert fb.busy_reason(tmp_path, 600, NOW) is not None


def test_inflight_entry_is_busy_and_tmp_files_are_not(tmp_path):
    (tmp_path / "inflight").mkdir()
    (tmp_path / "inflight" / "x.tmp").write_text("")
    assert fb.busy_reason(tmp_path, 600, NOW) is None
    (tmp_path / "inflight" / "-100-7.json").write_text("{}")
    assert "inflight" in fb.busy_reason(tmp_path, 600, NOW)


def test_missing_data_dir_is_quiet(tmp_path):
    assert fb.busy_reason(tmp_path / "nope", 600, NOW) is None


def test_cli_exit_codes(tmp_path):
    p = subprocess.run([sys.executable, str(SCRIPT), "--data-dir", str(tmp_path)], capture_output=True, text=True)
    assert p.returncode == 1
    (tmp_path / "inflight").mkdir()
    (tmp_path / "inflight" / "a.json").write_text("{}")
    p = subprocess.run([sys.executable, str(SCRIPT), "--data-dir", str(tmp_path)], capture_output=True, text=True)
    assert p.returncode == 0 and p.stdout.strip()


def _inflight(tmp_path, name, started):
    d = tmp_path / "inflight"
    d.mkdir(exist_ok=True)
    (d / name).write_text(json.dumps({"chat_id": -100, "message_id": 1, "started_at": started}))


def test_inflight_started_within_six_hours_is_busy(tmp_path):
    _inflight(tmp_path, "-100-1.json", ns(NOW - timedelta(hours=5, minutes=59)))
    assert "inflight" in fb.busy_reason(tmp_path, 600, NOW)


def test_inflight_older_than_six_hours_is_a_stale_leftover_not_busy(tmp_path):
    _inflight(tmp_path, "-100-1.json", ns(NOW - timedelta(hours=6, minutes=1)))
    assert fb.busy_reason(tmp_path, 600, NOW) is None


def test_one_live_record_among_stale_ones_is_still_busy(tmp_path):
    _inflight(tmp_path, "-100-1.json", ns(NOW - timedelta(days=2)))
    _inflight(tmp_path, "-100-2.json", ns(NOW - timedelta(minutes=3)))
    assert "inflight" in fb.busy_reason(tmp_path, 600, NOW)


def test_unreadable_record_falls_back_to_file_age(tmp_path):
    import os
    d = tmp_path / "inflight"
    d.mkdir()
    f = d / "-100-9.json"
    f.write_text("not json")
    old = (NOW - timedelta(hours=7)).timestamp()
    os.utime(f, (old, old))
    assert fb.busy_reason(tmp_path, 600, NOW) is None
    new = (NOW - timedelta(minutes=1)).timestamp()
    os.utime(f, (new, new))
    assert "inflight" in fb.busy_reason(tmp_path, 600, NOW)
