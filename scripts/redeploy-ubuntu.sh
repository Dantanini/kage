#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# kage 可能跑在系統服務或使用者服務。偵測邏輯只有一份，見 lib/kage-service.sh。
. ./scripts/lib/kage-service.sh
echo "[redeploy] stopping kage... (scope=$KAGE_SERVICE_SCOPE)"
$KAGE_SYSTEMCTL stop kage
echo "[redeploy] building release..."
source "$HOME/.cargo/env"
KAGE_V3_DATA_DIR=$HOME/kage-data cargo build --release
echo "[redeploy] starting kage..."
$KAGE_SYSTEMCTL start kage
sleep 2
$KAGE_SYSTEMCTL status kage --no-pager | head -5
