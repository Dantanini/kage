#!/bin/sh
# inflight-preflight.sh — 停掉 kage 之前，先看有沒有人正在被回答。
#
# 為什麼需要這支
# --------------
# kage.service 是 KillMode=control-group，停掉它會連整個 cgroup 一起帶走。
# 所以任何一次重啟，都可能把某個 agent 正在跑到一半的回合砍掉。
#
# 程式裡本來就有這個守衛，但它**只裝在 `/deploy` 上**：
# `in_flight.snapshot()` 全 repo 只有一個消費者，就是 `/deploy` 的 preflight。
# `/restart`、這支 restart.sh、以及直接下 `systemctl restart kage`，三條路都沒有。
#
#
# 這支就是給 shell 那一側用的同一道牆。
#
# 為什麼讀磁碟而不是問程式
# ------------------------
# `InFlightRegistry` 活在 kage 的記憶體裡，shell 拿不到。
# `InflightJournal` 會把每個在飛的回合寫成 `<data_dir>/inflight/<chat>-<msg>.json`,
# 成功送出才刪除 —— 那份紀錄本來就是為「被砍之後還知道掉了什麼」而存在的，
# 拿來當停機前的檢查是同一份事實，不用新增機制。
#
# 用法：
#   . "$(dirname "$0")/lib/inflight-preflight.sh"
#   inflight_report            # 印出正在跑的回合；有的話回傳 1
#
# 環境變數：
#   KAGE_V3_DATA_DIR   資料目錄（預設 ~/kage-data）

inflight_dir() {
    printf '%s/inflight' "${KAGE_V3_DATA_DIR:-$HOME/kage-data}"
}

# 印出正在飛的回合。有 → 回傳 1；沒有 → 回傳 0。
#
# 刻意用 python3 解析而不是 grep：訊息本文可能含引號、換行、大括號，
# grep 版本會在最需要它可靠的時候給出錯的答案。
inflight_report() {
    dir=$(inflight_dir)
    [ -d "$dir" ] || return 0

    python3 - "$dir" <<'PY'
import json, pathlib, sys, datetime

d = pathlib.Path(sys.argv[1])
rows = []
for f in sorted(d.glob("*.json")):
    try:
        e = json.loads(f.read_text(encoding="utf-8"))
    except Exception:
        # 壞掉的紀錄也算「有東西在飛」——讀不懂不等於沒事。
        rows.append(("(無法解析)", "?", f.name))
        continue
    started = e.get("started_at", "")
    try:
        t = datetime.datetime.fromisoformat(started.replace("Z", "+00:00"))
        mins = int((datetime.datetime.now(datetime.timezone.utc) - t).total_seconds() // 60)
        age = f"{mins} 分鐘"
    except Exception:
        age = "?"
    who = e.get("agent") or f"（尚未路由 · {e.get('source_role', '?')}）"
    text = " ".join((e.get("text") or "").split())
    if len(text) > 40:
        text = text[:40] + "…"
    rows.append((who, age, text))

if not rows:
    sys.exit(0)

print("⚠️  有回合正在處理中，重啟會把它們砍掉：")
print()
for who, age, text in rows:
    print(f"    {who}　已跑 {age}")
    print(f"      「{text}」")
print()
sys.exit(1)
PY
}
