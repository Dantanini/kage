#!/usr/bin/env bash
# 共用：判斷 kage 現在是「系統服務」還是「使用者服務」，並給出正確的控制指令。
#
#
# 用法：
#   . "$(dirname "$0")/lib/kage-service.sh"
#   $KAGE_SYSTEMCTL restart kage
#
# 系統服務模式下不需要 sudo：install-system-service.sh 裝的 polkit 規則已經
# 針對 kage.service 放行。

# 系統 unit 檔存在 = 系統服務模式。用檔案存在與否判斷，而不是問 systemctl
# 「哪個是 active」——遷移途中兩邊可能都在，或都不在，那時 active 狀態會給
# 出錯誤答案，unit 檔的位置才是唯一可靠的事實。
if [ -f /etc/systemd/system/kage.service ]; then
    KAGE_SYSTEMCTL="systemctl"
    KAGE_JOURNALCTL="journalctl"
    KAGE_SERVICE_SCOPE="system"
else
    KAGE_SYSTEMCTL="systemctl --user"
    KAGE_JOURNALCTL="journalctl --user"
    KAGE_SERVICE_SCOPE="user"
fi
export KAGE_SYSTEMCTL KAGE_JOURNALCTL KAGE_SERVICE_SCOPE
