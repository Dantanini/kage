#!/bin/sh
# 重啟 kage bot（確保只有一個 instance）

# kage 可能跑在系統服務或使用者服務。偵測邏輯只有一份，見 lib/kage-service.sh。
. "$(dirname "$0")/lib/kage-service.sh"
. "$(dirname "$0")/lib/inflight-preflight.sh"

if [ "$1" != "--force" ]; then
    if ! inflight_report; then
        echo "確定要中斷就加 --force：$0 --force"
        exit 1
    fi
else
    echo "[--force] 略過在飛檢查，正在跑的回合會被中斷。"
fi

# Kill any rogue manual processes
pgrep -f "python3 bot.py" | while read pid; do
    # Don't kill the systemd-managed one (it will be restarted by systemctl)
    UNIT=$(ps -p "$pid" -o unit= 2>/dev/null)
    if [ "$UNIT" != "kage.service" ]; then
        echo "Killing rogue bot process: $pid"
        kill -9 "$pid" 2>/dev/null
    fi
done

sleep 1


$KAGE_SYSTEMCTL restart kage
sleep 2
$KAGE_SYSTEMCTL status kage --no-pager | head -5
