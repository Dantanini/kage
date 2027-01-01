"""Group nightly service diagnostics by agent and deliver a single summary."""

import ast
import importlib.util
import json
import subprocess
import sys
from datetime import datetime
from pathlib import Path

import pytest

ROOT = Path(__file__).parent.parent
SCRIPT = ROOT / "scripts" / "night_digest.py"


def load():
    spec = importlib.util.spec_from_file_location("night_digest", SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    sys.modules["night_digest"] = mod
    spec.loader.exec_module(mod)
    return mod


@pytest.fixture
def nd():
    return load()


NOW = datetime(2026, 10, 26, 7, 30)


def jline(when: str, msg: str) -> dict:
    """一筆 journalctl -o json 的紀錄（MESSAGE 照 kage 的 tracing 格式，帶 ANSI 色碼）。"""
    ts = int(datetime.fromisoformat(when).timestamp() * 1_000_000)
    return {"__REALTIME_TIMESTAMP": str(ts), "MESSAGE": msg}


CAL = "\x1b[2m2026-10-25T14:00:05Z\x1b[0m \x1b[33m WARN\x1b[0m \x1b[2mkage::calendar\x1b[0m: refresh failed: 逾時（超過 2 秒），沿用上次資料 calendar=\"家族\""
CODEX_NOISE = "2026-10-25T14:14:29Z  WARN kage::app_server::stderr: \\x1b[2m2026-10-25T14:14:29Z\\x1b[0m \\x1b[31mERROR\\x1b[0m codex_models_manager::manager: failed to refresh available models: request timed out"
DISPATCH = "2026-10-25T16:50:41Z ERROR turn{trace=c493-10252350}: kage::cron: dispatch failed: agent 總管 timed out job=\"self-總管-1025-2350\" agent=\"總管\""
APPROVAL = "2026-10-25T19:08:00Z  WARN kage::bot::approval: approval timed out — defaulting to DenyOnce id=000000006 agent=Kitchen vendor=codex request=shell: /bin/bash -lc 'x'"
BY_THREAD = "2026-10-25T19:30:00Z  WARN turn{trace=t77-m30758}: kage::cron: memory mirror left files alone — the copy there has lines the source lacks files=[\"MEMORY.md\"]"
INFO = "2026-10-25T15:00:00Z  INFO kage::cron: tick"


@pytest.fixture
def world(tmp_path):
    data = tmp_path / "data"
    (data / "mem-watch").mkdir(parents=True)
    (data / "config.yaml").write_text(
        "roles:\n  owner:\n    chat_id: 111\n"
        "routing:\n  classifier_model: a\n  fallback_agent: Hub\n"
        "agents:\n  - name: Hub\n    thread_id: 2\n  - name: Kitchen\n    thread_id: 77\n",
        encoding="utf-8",
    )
    hist = data / "mem-watch" / "history.csv"
    rows = ["time,avail_mb,shmem_mb,desktop_shmem_mb,kage_mb,swap_used_mb"]
    for h in ["2026-10-25 22:00", "2026-10-26 01:00", "2026-10-26 07:20"]:
        rows.append(f"{h},9000,500,150,300,0")
    hist.write_text("\n".join(rows) + "\n", encoding="utf-8")
    return data


class Sender:
    def __init__(self):
        self.calls = []

    def __call__(self, text):
        self.calls.append(text)


def run(nd, data, records, now=NOW):
    sent = Sender()
    code = nd.main(["--data-dir", str(data)], now=now, journal=lambda s, e: records, send=sent)
    return code, sent


# ---- 時間窗 ----

def test_window_is_last_night_22_to_0730(nd):
    s, e = nd.night_window(datetime(2026, 10, 26, 7, 30))
    assert s == datetime(2026, 10, 25, 22, 0)
    assert e == datetime(2026, 10, 26, 7, 30)
    s2, e2 = nd.night_window(datetime(2026, 10, 26, 9, 50))
    assert (s2, e2) == (s, e), "07:30 之後補跑，看的還是同一晚"


def test_journalctl_is_asked_for_exactly_that_window(nd, monkeypatch):
    seen = []

    def fake_run(cmd, **kw):
        seen.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr(nd.subprocess, "run", fake_run)
    nd.read_journal(datetime(2026, 10, 25, 22, 0), datetime(2026, 10, 26, 7, 30))
    assert len(seen) == 1
    cmd = seen[0]
    assert cmd[0] == "journalctl"
    assert "-u" in cmd and cmd[cmd.index("-u") + 1] == "kage"
    assert "2026-10-25 22:00:00" in cmd and "2026-10-26 07:30:00" in cmd
    assert "json" in cmd


def test_journal_records_outside_the_window_are_dropped(nd, world):
    recs = [jline("2026-10-25T21:59:00", DISPATCH), jline("2026-10-26T07:31:00", DISPATCH)]
    code, sent = run(nd, world, recs)
    assert code == 0
    assert "都沒問題" in sent.calls[0]


# ---- 沒問題 ----

def test_clean_night_says_n_checks_all_fine(nd, world):
    code, sent = run(nd, world, [jline("2026-10-25T23:00:00", INFO)])
    assert code == 0
    assert len(sent.calls) == 1
    assert f"夜間檢查 {len(nd.CHECKS)} 項都沒問題" in sent.calls[0]


def test_known_harmless_noise_does_not_count_as_a_problem(nd, world):
    recs = [jline("2026-10-25T23:00:00", CODEX_NOISE)] * 5
    _, sent = run(nd, world, recs)
    assert "都沒問題" in sent.calls[0]
    assert "5" in sent.calls[0], "略過幾筆要講，不能讓人以為完全沒紀錄"


# ---- 有問題：誰／什麼問題／建議 ----

def test_problems_name_the_agent_the_issue_and_the_advice(nd, world):
    recs = [
        jline("2026-10-26T00:50:41", DISPATCH),
        jline("2026-10-26T03:08:00", APPROVAL),
        jline("2026-10-26T03:30:00", BY_THREAD),
    ]
    _, sent = run(nd, world, recs)
    text = sent.calls[0]
    assert "都沒問題" not in text
    assert "總管" in text and nd.RULES["dispatch_timeout"].label in text
    assert "Kitchen" in text and nd.RULES["approval_denied"].label in text
    for key in ["dispatch_timeout", "approval_denied", "memory_mirror"]:
        assert nd.RULES[key].advice in text, f"{key} 要附固定建議"


def test_the_mirror_rule_matches_what_the_nightly_run_logs(nd):
    """規則認的字樣要跟程式印的同一句，改了一邊就會落到「其他警告」。"""
    source = (ROOT / "src" / "cron" / "maintenance.rs").read_text(encoding="utf-8")
    logged = [p for p in nd.RULES["memory_mirror"].patterns if f'"{p}"' in source]
    assert logged, "沒有任何一個字樣是現在的程式會印的"
    assert nd.classify(f"WARN kage::cron: {logged[0]} files=[\"a.md\"]") == "memory_mirror"


def test_agent_comes_from_the_trace_thread_when_no_agent_field(nd, world):
    _, sent = run(nd, world, [jline("2026-10-26T03:30:00", BY_THREAD)])
    line = [l for l in sent.calls[0].splitlines() if nd.RULES["memory_mirror"].label in l][0]
    assert "Kitchen" in line, "trace=t77-… 要對回 config.yaml 的 thread 77"


def test_same_problem_is_grouped_once_with_a_count(nd, world):
    recs = [jline(f"2026-10-26T0{h}:00:00", DISPATCH) for h in range(1, 6)]
    _, sent = run(nd, world, recs)
    lines = [l for l in sent.calls[0].splitlines() if nd.RULES["dispatch_timeout"].label in l]
    assert len(lines) == 1, "同一 agent 同一問題只列一行"
    assert "×5" in lines[0]
    assert "01:00" in lines[0] and "05:00" in lines[0], "第一次與最後一次時間"


def test_unknown_warnings_still_surface_as_other(nd, world):
    weird = "2026-10-25T19:00:00Z ERROR kage::something: brand new failure"
    _, sent = run(nd, world, [jline("2026-10-26T01:00:00", weird)])
    assert nd.RULES["other"].label in sent.calls[0]
    assert "brand new failure" in sent.calls[0], "沒分類的要附一句原文，才知道是什麼"


def test_calendar_failures_are_their_own_check(nd, world):
    recs = [jline(f"2026-10-25T2{m}:00:00", CAL) for m in (2, 3)]
    _, sent = run(nd, world, recs)
    text = sent.calls[0]
    assert "日曆" in text and "家族" in text and "×2" in text
    assert nd.CAL_ADVICE in text


def test_memory_alert_overnight_is_reported(nd, world):
    hist = world / "mem-watch" / "history.csv"
    hist.write_text(hist.read_text() + "2026-10-26 04:10,1000,9000,8000,300,0\n", encoding="utf-8")
    _, sent = run(nd, world, [])
    text = sent.calls[0]
    assert "記憶體" in text and "04:10" in text
    assert "都沒問題" not in text


def test_memory_rows_outside_the_night_are_ignored(nd, world):
    hist = world / "mem-watch" / "history.csv"
    hist.write_text(hist.read_text() + "2026-10-26 09:00,1000,9000,8000,300,0\n", encoding="utf-8")
    _, sent = run(nd, world, [])
    assert "都沒問題" in sent.calls[0]


def test_no_memory_rows_overnight_is_a_problem(nd, world):
    """mem_watch 整晚沒寫紀錄＝看門狗自己沒在跑，要講。"""
    (world / "mem-watch" / "history.csv").write_text(
        "time,avail_mb,shmem_mb,desktop_shmem_mb,kage_mb,swap_used_mb\n", encoding="utf-8")
    _, sent = run(nd, world, [])
    assert nd.MEM_SILENT in sent.calls[0]


def test_unreadable_journal_is_a_problem_not_a_clean_night(nd, world):
    def broken(s, e):
        raise RuntimeError("journalctl: permission denied")

    sent = Sender()
    nd.main(["--data-dir", str(world)], now=NOW, journal=broken, send=sent)
    assert len(sent.calls) == 1
    assert "都沒問題" not in sent.calls[0]
    assert "permission denied" in sent.calls[0]


# ---- 只發一則 ----

def test_huge_night_is_still_one_message_within_telegram_limit(nd, world):
    # 400 個不同 agent＝400 行（同 agent 同類會被合併成一行，不夠長）
    recs = [jline("2026-10-26T01:00:00",
                  f'2026-10-25T17:00:00Z ERROR kage::cron: dispatch failed: timed out agent="a{i}"')
            for i in range(400)]
    _, sent = run(nd, world, recs)
    assert len(sent.calls) == 1
    assert len(sent.calls[0]) <= 4096
    assert "其餘略" in sent.calls[0], "截斷要講，不能悄悄少一截"


def test_send_failure_exits_nonzero(nd, world, capsys):
    def boom(text):
        raise RuntimeError("TG down")

    code = nd.main(["--data-dir", str(world)], now=NOW, journal=lambda s, e: [], send=boom)
    assert code == 1
    error = capsys.readouterr().err
    assert "RuntimeError" in error and "TG down" not in error


def test_dry_run_prints_and_never_sends(nd, world, capsys):
    sent = Sender()
    code = nd.main(["--data-dir", str(world), "--dry-run"], now=NOW, journal=lambda s, e: [], send=sent)
    assert code == 0
    assert sent.calls == []
    assert "都沒問題" in capsys.readouterr().out


def _main_fn():
    tree = ast.parse(SCRIPT.read_text(encoding="utf-8"))
    return next(n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "main")


def test_call_site_main_sends_exactly_once_and_never_in_a_loop():
    """呼叫點守衛：main 裡叫 send 的地方只有一處，而且不在任何迴圈裡。"""
    fn = _main_fn()
    needle = "se" + "nd"
    calls = []

    def walk(node, in_loop):
        for child in ast.iter_child_nodes(node):
            loop = in_loop or isinstance(child, (ast.For, ast.While, ast.AsyncFor,
                                                 ast.ListComp, ast.GeneratorExp))
            if isinstance(child, ast.Call) and isinstance(child.func, ast.Name) and child.func.id == needle:
                calls.append(loop)
            walk(child, loop)

    walk(fn, False)
    assert calls == [False], f"send 呼叫點：{calls}（要剛好一處、不在迴圈內）"


def test_default_sender_posts_to_the_supervisor_topic(nd, world, monkeypatch):
    got = {}

    class Resp:
        status = 200

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

    def fake_urlopen(url, data=None, timeout=None):
        got["url"], got["data"] = url, data.decode()
        return Resp()

    monkeypatch.setattr(nd.urllib.request, "urlopen", fake_urlopen)
    monkeypatch.setenv("TELEGRAM_BOT_TOKEN", "T0K")
    nd.post_to_supervisor(world, "hello")
    assert "botT0K/sendMessage" in got["url"]
    assert "message_thread_id=2" in got["data"] and "chat_id=111" in got["data"]


def test_never_calls_a_model(nd, world, monkeypatch):
    """確定性腳本：唯一的外部指令是 journalctl。"""
    seen = []

    def fake_run(cmd, **kw):
        seen.append(cmd[0])
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr(nd.subprocess, "run", fake_run)
    nd.main(["--data-dir", str(world), "--dry-run"], now=NOW)
    assert seen == ["journalctl"]
    src = SCRIPT.read_text(encoding="utf-8").lower()
    for word in ["anthropic", "openai", "claude ", "codex exec"]:
        assert word not in src


# codex review #344 P2：無害只限「逾時／連不上」那種；kage 自己的 model/list 逾時也算
QUOTA_AUTH = "2026-10-25T14:00:04Z  WARN turn{trace=t2-m1}: kage::app_server: account/rateLimits/read failed error=server error -32600: unauthorized"
MODEL_LIST_TIMEOUT = "2026-10-25T14:00:04Z  WARN kage::app_server: model/list failed error=request timed out"


def test_quota_failure_that_is_not_a_timeout_is_a_problem(nd, world):
    _, sent = run(nd, world, [jline("2026-10-25T23:00:00", QUOTA_AUTH)])
    assert "都沒問題" not in sent.calls[0]
    assert "unauthorized" in sent.calls[0]


def test_kage_model_list_timeout_is_harmless_noise(nd, world):
    _, sent = run(nd, world, [jline("2026-10-25T23:00:00", MODEL_LIST_TIMEOUT)])
    assert "都沒問題" in sent.calls[0]
    assert "1 筆" in sent.calls[0]


# codex review #344 二審 P2：dispatch failed 不一定是逾時（額度用完、上游忙、後端錯）
DISPATCH_QUOTA = '2026-10-25T16:50:41Z ERROR turn{trace=c1-1}: kage::cron: dispatch failed: rate limited until 05:00 job="x" agent="總管"'


def test_dispatch_failure_that_is_not_a_timeout_keeps_its_real_cause(nd, world):
    _, sent = run(nd, world, [jline("2026-10-26T01:00:00", DISPATCH_QUOTA)])
    text = sent.calls[0]
    assert nd.RULES["dispatch_timeout"].label not in text, "額度用完不能說成逾時、叫人重跑"
    assert "rate limited" in text, "原因要留著"


TG_BLIP = "2026-10-25T17:00:00Z ERROR teloxide::error_handlers: An error from the update listener: Network(reqwest::Error { kind: Request, url: Url { host: Some(Domain(\"api.telegram.org\")) }, source: hyper_util::client::legacy::Error(Connect, ConnectError(\"dns error\")) })"
TG_BODY_TIMEOUT = "2026-10-25T17:00:00Z ERROR teloxide::error_handlers: An error from the update listener: Network(reqwest::Error { kind: Body, source: TimedOut })"
TG_REACT = "2026-10-25T17:00:00Z  WARN kage::bot::react: set_message_reaction request error error=network: error sending request for url (https://api.telegram.org/bot<redacted>/setMessageReaction) emoji=\"👀\""
TG_OTHER_POLLER = "2026-10-25T17:00:00Z ERROR teloxide::error_handlers: An error from the update listener: Api(TerminatedByOtherGetUpdates)"
APPROVAL_CURL_TG = "2026-10-25T19:08:00Z  WARN kage::bot::approval: approval timed out — defaulting to DenyOnce id=7 agent=總管 vendor=codex request=shell: curl https://api.telegram.org/x"


def _night_at(*hm):
    return [f"2026-10-{'25' if h >= 22 else '26'}T{h:02d}:{m:02d}:00" for h, m in hm]


def test_short_telegram_outage_is_known_harmless(nd, world):
    recs = [jline(t, TG_BLIP) for t in _night_at((1, 0), (1, 5), (1, 20), (1, 40))]
    recs.append(jline("2026-10-26T01:10:00", TG_BODY_TIMEOUT))
    recs.append(jline("2026-10-26T01:15:00", TG_REACT))
    _, sent = run(nd, world, recs)
    text = sent.calls[0]
    assert "都沒問題" in text, "一小段時間斷線、kage 會重試，不算問題"
    assert "6 筆" in text and nd.RULES["tg_network"].label in text, "略過幾筆、略過的是什麼要講"


def test_telegram_outage_lasting_the_night_is_reported(nd, world):
    hours = [(h, m) for h in (23, 0, 1, 2, 3) for m in (0, 30)]
    _, sent = run(nd, world, [jline(t, TG_BLIP) for t in _night_at(*hours)])
    text = sent.calls[0]
    assert "都沒問題" not in text, "持續好幾小時連不上＝真的斷了"
    line = [l for l in text.splitlines() if nd.RULES["tg_network"].label in l][0]
    assert "×10" in line and "23:00" in line and "03:30" in line


def test_scattered_blips_across_the_night_are_not_persistent(nd, world):
    """每次都只斷一下，但分散在整晚＝仍是短暫斷線（中間有通）。"""
    _, sent = run(nd, world, [jline(t, TG_BLIP) for t in _night_at((22, 10), (1, 10), (4, 10), (7, 10))])
    assert "都沒問題" in sent.calls[0]


def test_another_poller_on_the_same_token_is_not_a_network_blip(nd, world):
    _, sent = run(nd, world, [jline("2026-10-26T01:00:00", TG_OTHER_POLLER)])
    text = sent.calls[0]
    assert "都沒問題" not in text, "有別的程式在用同一個 bot token 收訊息，不是斷線"
    assert "TerminatedByOtherGetUpdates" in text


def test_auto_denied_permission_is_still_a_problem_even_amid_telegram_noise(nd, world):
    recs = [jline("2026-10-26T01:00:00", TG_BLIP), jline("2026-10-26T03:08:00", APPROVAL_CURL_TG)]
    _, sent = run(nd, world, recs)
    text = sent.calls[0]
    assert "都沒問題" not in text
    assert nd.RULES["approval_denied"].label in text and "總管" in text
    assert not nd.RULES["approval_denied"].harmless


def test_longest_stretch_is_measured_in_time_not_slots(nd, world):
    """codex review #348 P2：兩段格數一樣時，要挑實際時間長的那段來判斷。"""
    first = [(22, 0), (0, 29), (0, 30), (1, 0), (1, 30), (2, 0), (2, 30)]
    second = [(4, 0), (4, 30), (5, 0), (5, 30), (6, 0), (6, 59)]
    _, sent = run(nd, world, [jline(t, TG_BLIP) for t in _night_at(*first, *second)])
    assert "都沒問題" not in sent.calls[0], "04:00–06:59 連續快 3 小時，超過門檻要報"


TG_RETRY_AFTER = "2026-10-25T17:00:00Z  WARN kage::bot::tg_sender: TG RetryAfter — sleeping then retrying chunk send attempt=1 wait_secs=2 chat_id=-100"


def test_telegram_rate_limit_retry_is_known_harmless(nd, world):
    """codex review #348 P1：tg_sender 的 RetryAfter 那行不帶網址，也要認得是 Telegram 短暫的。"""
    _, sent = run(nd, world, [jline("2026-10-26T01:00:00", TG_RETRY_AFTER)])
    assert "都沒問題" in sent.calls[0]
    assert nd.RULES["tg_network"].label in sent.calls[0]


SCRATCH_RETRY = "2026-10-25T17:00:00Z  WARN kage::bot::scratchpad: scratchpad edit failed (ignored) error=Retry after 11s msg_id=28745"
REACT_400 = "2026-10-25T17:00:00Z  WARN kage::bot::react: set_message_reaction request error error=HTTP 400 Bad Request emoji=\"👀\""


def test_scratchpad_rate_limit_is_harmless_but_a_400_is_not(nd, world):
    _, sent = run(nd, world, [jline("2026-10-26T01:00:00", SCRATCH_RETRY)])
    assert "都沒問題" in sent.calls[0], "暫存訊息被限流、kage 已忽略＝短暫的"
    _, sent = run(nd, world, [jline("2026-10-26T01:00:00", REACT_400)])
    assert "都沒問題" not in sent.calls[0], "400 是請求本身錯，不是斷線"


def test_the_reworded_cron_send_failure_still_counts_as_reply_lost(nd):
    """scheduler.rs 10/30 把「cron reply lost」改成實話（文字其實已排隊重送）；
    夜間檢查要照樣認得，不能掉進「其他警告」。舊字樣也照認（舊 log）。"""
    new = "cron reply send failed (refused text is parked for retry): timed out"
    assert nd.classify(new) == "reply_lost"
    assert nd.classify("send failed (cron reply lost): timed out") == "reply_lost"


# ── 主 agent 名稱來自設定（不寫死）──────────────────────────────────

@pytest.mark.parametrize("routing,expected", [
    ("routing:\n  fallback_agent: Hub\n", "Hub"),
    ("routing:\n  fallback_agent: Hub\n  supervisor_agent: Kitchen\n", "Kitchen"),
    ("routing:\n  supervisor_agent: null\n  fallback_agent: \"Hub\"  # 預設\n", "Hub"),
    ("routing:\n  supervisor_agent: 'Kitchen'\n  fallback_agent: Hub\nagents: []\n", "Kitchen"),
])
def test_main_agent_name_is_supervisor_else_fallback(nd, tmp_path, routing, expected):
    (tmp_path / "config.yaml").write_text("roles: {}\n" + routing, encoding="utf-8")
    assert nd.main_agent_name(tmp_path) == expected


def test_main_agent_name_fails_loudly_instead_of_guessing(nd, tmp_path):
    with pytest.raises(RuntimeError):
        nd.main_agent_name(tmp_path)  # 沒有 config.yaml
    (tmp_path / "config.yaml").write_text("roles: {}\nrouting:\n  classifier_model: a\n", encoding="utf-8")
    with pytest.raises(RuntimeError):
        nd.main_agent_name(tmp_path)


def test_post_goes_to_the_configured_main_agents_thread(nd, world, monkeypatch):
    (world / "config.yaml").write_text(
        "roles:\n  owner:\n    chat_id: 111\n"
        "routing:\n  fallback_agent: Kitchen\n  supervisor_agent: Garden\n"
        "agents:\n  - name: Kitchen\n    thread_id: 5\n  - name: Garden\n    thread_id: 9\n",
        encoding="utf-8",
    )
    got = {}

    class Resp:
        status = 200
        def __enter__(self): return self
        def __exit__(self, *a): return False

    monkeypatch.setattr(nd.urllib.request, "urlopen",
                        lambda url, data=None, timeout=None: got.update(data=data.decode()) or Resp())
    monkeypatch.setenv("TELEGRAM_BOT_TOKEN", "T0K")
    nd.post_to_supervisor(world, "hi")
    assert "message_thread_id=9" in got["data"]


def test_the_script_names_no_agent_literally():
    src = (Path(__file__).resolve().parent.parent / "scripts" / "night_digest.py").read_text(encoding="utf-8")
    assert "SUPERVISOR" not in src
