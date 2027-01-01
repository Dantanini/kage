#!/usr/bin/env bash
# 共用：/deploy 的「交棒」協定——build 完之後，由 kage 自己等回合跑完再重啟，
# 而不是腳本直接 restart 把在跑的工作砍掉。
#
# 檔案協定（Rust 端實作同一份，兩邊不可各改各的）：
#   D = ${KAGE_V3_DATA_DIR:-$HOME/kage-data}/restart
#   D/handoff.pid   kage 開機時寫入自己的 PID（十進位 + 換行）
#   deploy.env      kage 接手一次部署時寫入 KAGE_DEPLOY_ID=<id>；舊版 kage 不寫
#   D/build.done    腳本寫：id= / status=ok|failed / rev= / reason=（四行）
#   D/build.taken   kage 收下後把 build.done 改名成這個
#   D/build.expired 腳本等不到 kage 時把 build.done 改名成這個
#
# 可測試性：這支 lib「不」自己 source kage-service.sh，只使用呼叫端已經設好的
# $KAGE_SYSTEMCTL（主腳本先 source 了 lib/kage-service.sh）。測試把
# KAGE_SYSTEMCTL 指向一支假的 systemctl 腳本即可，不必碰真的 systemd。

kage_handoff_dir() {
    echo "${KAGE_V3_DATA_DIR:-$HOME/kage-data}/restart"
}

# 目前 kage 服務的主 PID（停掉時 systemd 會回 0 或空字串）。
kage_main_pid() {
    $KAGE_SYSTEMCTL show kage -p MainPID --value 2>/dev/null | tr -d '[:space:]'
}

# 0 = 正在跑的 kage 看得懂交棒協定，而且這次部署是它發起的。
# 條件缺一不可：有 deploy id、handoff.pid 存在、且 pid 就是現在的主程序
# （過期的 pid 檔 = 上一個 kage 留下的，不能信）。
kage_can_take_over() {
    [ -n "${KAGE_DEPLOY_ID:-}" ] || return 1
    local f pid main
    f="$(kage_handoff_dir)/handoff.pid"
    [ -f "$f" ] || return 1
    pid=$(tr -d '[:space:]' <"$f" 2>/dev/null)
    main=$(kage_main_pid)
    [ -n "$main" ] && [ "$main" != "0" ] || return 1
    [ -n "$pid" ] && [ "$pid" = "$main" ]
}

# kage_write_build_done <status> <rev> <reason> — 原子寫入：先寫 .tmp 再 mv。
kage_write_build_done() {
    local status="$1" rev="$2" reason="${3:-}" d
    d="$(kage_handoff_dir)"
    mkdir -p "$d" || return 1
    reason="${reason//$'\n'/ }"
    reason="${reason//$'\r'/ }"
    {
        printf 'id=%s\n' "${KAGE_DEPLOY_ID:-}"
        printf 'status=%s\n' "$status"
        printf 'rev=%s\n' "$rev"
        printf 'reason=%s\n' "$reason"
    } >"$d/build.done.tmp" || return 1
    mv -f "$d/build.done.tmp" "$d/build.done"
}

# kage_hand_off <rev> — 0 = kage 收下了（會自己重啟）；1 = 沒人收，呼叫端自己重啟。
kage_hand_off() {
    local rev="$1" d wait i
    d="$(kage_handoff_dir)"
    wait="${KAGE_HANDOFF_WAIT:-60}"
    kage_write_build_done ok "$rev" "" || return 1
    for ((i = 0; i < wait; i++)); do
        [ -e "$d/build.done" ] || return 0
        sleep 1
    done
    [ -e "$d/build.done" ] || return 0
    # 逾時：自己把它收回。mv 成功 = kage 真的沒拿；mv 失敗 = 最後一刻被拿走了。
    if mv "$d/build.done" "$d/build.expired" 2>/dev/null; then
        return 1
    fi
    return 0
}

# kage_report_failure <reason> — 失敗時告訴 kage（讓它回報、解除等待）。
# 不等待、永遠回 0：不能改變主腳本原本的結束路徑。
kage_report_failure() {
    if kage_can_take_over; then
        kage_write_build_done failed "" "${1:-}" || true
    fi
    return 0
}
