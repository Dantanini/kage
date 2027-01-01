#!/usr/bin/env bash
set -euo pipefail

# ── 這支必須用 sudo 跑，但所有路徑要對應「真正的使用者」而不是 root ──────────
if [[ $EUID -ne 0 ]]; then
    echo "需要 root：sudo bash $0" >&2
    exit 1
fi

KAGE_USER="${SUDO_USER:-}"
if [[ -z "$KAGE_USER" || "$KAGE_USER" == "root" ]]; then
    echo "抓不到原始使用者（SUDO_USER 是空的或 root）。請用 sudo 從一般帳號跑。" >&2
    exit 1
fi

KAGE_HOME="$(getent passwd "$KAGE_USER" | cut -d: -f6)"
KAGE_GROUP="$(id -gn "$KAGE_USER")"
KAGE_UID="$(id -u "$KAGE_USER")"
REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$REPO_DIR/target/release/kage"
DATA_DIR="$KAGE_HOME/kage-data"

echo "使用者     : $KAGE_USER ($KAGE_UID:$KAGE_GROUP)"
echo "家目錄     : $KAGE_HOME"
echo "執行檔     : $BIN"
echo "資料目錄   : $DATA_DIR"
echo

# kage 的 service PATH。單一來源：底下的檢查和寫進 unit 檔的是同一個字串，
# 所以「檢查通過」保證等於「服務跑得起來」。
SERVICE_PATH="$KAGE_HOME/.local/bin:$KAGE_HOME/.npm-global/bin:$KAGE_HOME/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin"

# ── 先檢查，不要裝到一半才發現東西不在 ──────────────────────────────────────
fail=0
[[ -x "$BIN" ]]      || { echo "✗ 找不到執行檔 $BIN — 先 cargo build --release" >&2; fail=1; }
[[ -d "$DATA_DIR" ]] || { echo "✗ 找不到資料目錄 $DATA_DIR" >&2; fail=1; }

# 用「服務將來實際會用的 PATH」找，不要用 login shell 找。
#
#
# 諷刺的是，這支腳本要修的本來就是「不要依賴繼承來的 shell 環境」，而檢查本身
# 卻犯了同一個錯。要問的問題從來不是「使用者的 shell 找不找得到」，而是
# 「服務的 PATH 找不找得到」——所以就照那個 PATH 找。
for cli in claude codex gemini; do
    p="$(PATH="$SERVICE_PATH" command -v "$cli" 2>/dev/null || true)"
    if [[ -n "$p" ]]; then
        echo "✓ $cli → $p"
    else
        echo "⚠ 找不到 $cli（走這個 dispatcher 的 agent 會失敗）"
    fi
done
[[ $fail -eq 0 ]] || exit 1
echo

# ── 停掉現有的 kage（不管它是哪一種服務）──────────────────────────────────
# 這一步不能失敗就算了。兩個 kage 同時活著會搶同一組 Telegram bot token
# （teloxide 的 getUpdates 只允許一個 consumer），症狀是兩邊都不停噴 conflict、
# 訊息隨機掉，而且很難一眼看出是雙實例造成的。所以停完要驗，沒停掉就中止。
#
# 使用者服務和系統服務都要停：這支腳本必須可以重跑（改了 unit 或 polkit 規則
# 之後就會重跑），而重跑時跑著的那個已經是系統服務了。只停使用者服務的話，
# 第二次執行會被自己的檢查擋下來。
echo "→ 停掉現有的 kage"
as_user() {
    sudo -u "$KAGE_USER" \
        XDG_RUNTIME_DIR="/run/user/$KAGE_UID" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$KAGE_UID/bus" \
        "$@"
}
as_user systemctl --user disable --now kage.service 2>/dev/null || true
[[ -f /etc/systemd/system/kage.service ]] && systemctl stop kage.service 2>/dev/null || true

for _ in 1 2 3 4 5; do
    pgrep -f "^$BIN\$" >/dev/null 2>&1 || break
    sleep 1
done
if pgrep -f "^$BIN\$" >/dev/null 2>&1; then
    echo "✗ 舊的 kage 還在跑（pid: $(pgrep -f "^$BIN\$" | tr '\n' ' ')）。" >&2
    echo "  兩個 kage 同時活著會搶同一組 bot token，所以這裡中止，什麼都沒改。" >&2
    echo "  先手動停掉再重跑：systemctl stop kage（或 systemctl --user stop kage）" >&2
    exit 1
fi
echo "✓ 現有的 kage 已停止"

# ── 寫系統 unit ─────────────────────────────────────────────────────────────
# 注意：系統 unit 裡 %h 會展開成 /root，不是使用者家目錄，所以這裡必須寫絕對
# 路徑。可攜性由這支腳本提供（每台機器重跑一次），不是靠 systemd 變數。
echo "→ 寫入 /etc/systemd/system/kage.service"
cat > /etc/systemd/system/kage.service <<UNIT
[Unit]
Description=kage multi-agent daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$KAGE_USER
Group=$KAGE_GROUP
WorkingDirectory=$REPO_DIR
ExecStart=$BIN
Environment=HOME=$KAGE_HOME
Environment=KAGE_V3_DATA_DIR=$DATA_DIR
Environment=KAGE_WATCHDOG=1
Environment=PATH=$SERVICE_PATH
Restart=always
RestartSec=5

OOMPolicy=continue
# Tune these limits to leave capacity for other services.
MemoryHigh=5G
MemoryMax=6G
# 真的要殺人時，systemd-oomd 把 kage 排到最後。
ManagedOOMPreference=avoid

[Install]
WantedBy=multi-user.target
UNIT

# ── polkit：讓一般帳號不用 sudo 就能 restart kage ───────────────────────────
# 範圍限死在 kage.service 這一個 unit，其他服務一律不給。
echo "→ 寫入 /etc/polkit-1/rules.d/49-kage.rules"
cat > /etc/polkit-1/rules.d/49-kage.rules <<POLKIT
polkit.addRule(function(action, subject) {
    if (action.id != "org.freedesktop.systemd1.manage-units") return;
    if (subject.user != "$KAGE_USER") return;
    var unit = action.lookup("unit");
    if (unit == "kage.service") return polkit.Result.YES;
    if (unit == "kage-deploy.service") return polkit.Result.YES;
});
POLKIT
chmod 644 /etc/polkit-1/rules.d/49-kage.rules

# ── 部署用的具名 unit ───────────────────────────────────────────────────────
# 為什麼要有這個而不是讓 /deploy 臨時生一個：
#   1. polkit 比對得到（見上面的教訓）。
#   2. 它是獨立的系統服務，有自己的 cgroup，所以**天生**就活得過它自己執行的
#      那次 kage 重啟。原本要用臨時 unit 就是為了逃出 kage 的 cgroup——
#      kage.service 預設 KillMode=control-group 會把還在裡面的子行程一起收掉，
#      而「重啟 kage」這件事正是由那個子行程執行的，等於自己殺自己。
#   3. 沒有 [Install] 區段，所以不會開機自啟，只在被叫的時候跑一次。
echo "→ 寫入 /etc/systemd/system/kage-deploy.service"
cat > /etc/systemd/system/kage-deploy.service <<DEPLOYUNIT
[Unit]
Description=kage self-deploy (pull develop, rebuild, restart kage)
# 部署會重啟 kage，所以不要讓 systemd 認為兩者需要同時在線。
After=network-online.target

[Service]
Type=oneshot
User=$KAGE_USER
Group=$KAGE_GROUP
WorkingDirectory=$REPO_DIR
Environment=HOME=$KAGE_HOME
Environment=KAGE_V3_DATA_DIR=$DATA_DIR
Environment=PATH=$SERVICE_PATH
# 回報對象由 kage 在啟動前寫進這個檔案。開頭的 "-" 表示檔案不存在也不算錯誤，
# 手動執行時就只是寫 log 不發通知。
EnvironmentFile=-$DATA_DIR/deploy.env
ExecStart=/usr/bin/env bash $REPO_DIR/scripts/deploy-from-develop.sh
# build 可能跑好幾分鐘；預設的 90 秒會在中途把它砍掉。
TimeoutStartSec=1800
MemoryMax=6G
OOMPolicy=continue
DEPLOYUNIT
chmod 644 /etc/systemd/system/kage-deploy.service

# ── 啟動 ────────────────────────────────────────────────────────────────────
echo "→ daemon-reload + enable + start"
systemctl daemon-reload
systemctl enable --now kage.service

sleep 4
echo
systemctl status kage.service --no-pager | head -12
echo
echo "─────────────────────────────────────────────"
echo "完成。往後："
echo "  看 log    : journalctl -u kage -f        （不用再加 --user）"
echo "  重啟      : systemctl restart kage      （polkit 已放行，不用 sudo）"
echo "  開機自啟  : 已設定，不需要有人登入桌面"
echo "─────────────────────────────────────────────"
