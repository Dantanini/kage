#!/usr/bin/env bash
set -euo pipefail
# kage 可能跑在系統服務或使用者服務。偵測邏輯只有一份，見 lib/kage-service.sh。
. "$(dirname "$0")/lib/kage-service.sh"
echo "[restart] restarting kage... (scope=$KAGE_SERVICE_SCOPE)"
$KAGE_SYSTEMCTL restart kage
sleep 3
$KAGE_SYSTEMCTL status kage --no-pager | head -8
