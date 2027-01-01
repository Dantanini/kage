#!/usr/bin/env bash
# deploy-from-develop.sh — pull latest develop, rebuild, restart kage.
#
# Invoked by the /deploy TG command via `systemd-run` (so the script
# survives the kage.service restart it triggers — the default KillMode
# would reap children inside the service cgroup), or manually:
#   bash scripts/deploy-from-develop.sh
#
# Safe order: build BEFORE restart — a failed pull/build leaves the
# running daemon untouched. Progress + result are best-effort notified
# to the admin via TG DM; full output goes to $KAGE_V3_DATA_DIR/deploy.log.
#
# 交棒（lib/deploy-handoff.sh）：新版 kage 發起部署時會在 deploy.env 留下
# KAGE_DEPLOY_ID、並在 restart/handoff.pid 登記自己的 PID。build 成功後若確認
# 它看得懂，就只寫 restart/build.done 交給它——它等在跑的回合結束後自己重啟並回報，
# 這支不重啟。失敗時同樣寫 build.done（status=failed）。舊版 kage、或交棒逾時
# 沒人收，就走原本的直接重啟。
set -uo pipefail
cd "$(dirname "$0")/.."
. "$(dirname "$0")/lib/kage-service.sh"
. "$(dirname "$0")/lib/deploy-handoff.sh"
LOG="${KAGE_V3_DATA_DIR:-$HOME/kage-data}/deploy.log"

tg_notify() {
    local -
    set +x
    set +a
    local text="$1"
    local env_file="${KAGE_V3_DATA_DIR:-$HOME/kage-data}/.env"
    local token="" chat="${KAGE_DEPLOY_CHAT_ID:-}"
    local TELEGRAM_BOT_TOKEN
    export -n token TELEGRAM_BOT_TOKEN
    if [ -f "$env_file" ]; then
        token=$(grep -E '^TELEGRAM_BOT_TOKEN=' "$env_file" | head -1 | cut -d= -f2- | tr -d "\"'")
    fi
    token=${token%$'\r'}
    # Keep the single curl config line literal, even on malformed input.
    if [[ ! $token =~ ^[0-9]+:[a-zA-Z0-9_-]+$ ]]; then
        token=""
    fi
    if [ -z "$token" ] || [ -z "$chat" ]; then
        # Never echo the token itself.
        echo "[tg_notify] skipped (token_present=$([ -n "$token" ] && echo yes || echo no) chat_present=$([ -n "$chat" ] && echo yes || echo no)): $text"
        return 0
    fi
    set -- -d chat_id="$chat" --data-urlencode text="$text"
    if [ -n "${KAGE_DEPLOY_THREAD_ID:-}" ]; then
        set -- "$@" -d message_thread_id="${KAGE_DEPLOY_THREAD_ID}"
    fi
    # No credentials in argv. Ignore user curlrc (including tracing).
    curl -q --config - -s -o /dev/null --max-time 10 "$@" <<EOF || true
url = "https://api.telegram.org/bot${token}/sendMessage"
EOF
}

{
    echo "=== deploy start $(date -Iseconds) ==="
    git fetch origin develop || { tg_notify "❌ /deploy: git fetch 失敗 — 未部署，現行版本未動"; kage_report_failure "git fetch 失敗"; exit 1; }
    git checkout develop || { tg_notify "❌ /deploy: checkout develop 失敗 — 未部署"; kage_report_failure "checkout develop 失敗"; exit 1; }
    if ! git pull --ff-only origin develop; then
        DIRTY=$(git status --porcelain | head -5)
        BRANCH=$(git rev-parse --abbrev-ref HEAD)
        BEHIND=$(git rev-list --count HEAD..origin/develop 2>/dev/null || echo "?")
        AHEAD=$(git rev-list --count origin/develop..HEAD 2>/dev/null || echo "?")
        MSG="❌ /deploy: git pull 失敗 — 未部署，現行版本未動"
        MSG="${MSG}
分支：${BRANCH}　落後 ${BEHIND}　超前 ${AHEAD}"
        if [ -n "$DIRTY" ]; then
            MSG="${MSG}

未提交的變更擋住了 pull：
${DIRTY}"
            # Cargo.lock 是編譯產物，它擋住部署是最常見也最沒必要的一種。
            if git status --porcelain -- Cargo.lock | grep -q .; then
                MSG="${MSG}

Cargo.lock 是 build 產生的，可以直接丟掉：
git -C $(pwd) checkout -- Cargo.lock"
            fi
        elif [ "$AHEAD" != "0" ]; then
            MSG="${MSG}

develop 上有 ${AHEAD} 個沒推上去的 commit，pull 沒辦法快轉。"
        fi
        tg_notify "$MSG"
        kage_report_failure "git pull 失敗"
        exit 1
    fi
    # shellcheck disable=SC1091
    [ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
    touch build.rs
    if ! KAGE_V3_DATA_DIR="${KAGE_V3_DATA_DIR:-$HOME/kage-data}" cargo build --release; then
        tg_notify "❌ /deploy: cargo build 失敗 — 現行版本未動。詳見 deploy.log"
        kage_report_failure "cargo build 失敗"
        exit 1
    fi
    # 建置後、重啟前核對：build.rs 實際輸出的版號與 root 要等於這裡 changelog 的最大值。
    if ! VCHECK=$(bash scripts/check_built_version.sh "${CARGO_TARGET_DIR:-target}" 2>&1); then
        echo "$VCHECK"
        tg_notify "❌ /deploy: 版號對不上 — 沒有重啟（線上還是舊版；但新執行檔已建好，下次重啟會跑到它，請先修好再 /deploy）
${VCHECK}"
        kage_report_failure "版號對不上"
        exit 1
    fi
    echo "$VCHECK"
    REV=$(git rev-parse --short HEAD)
    # 交棒：kage 看得懂就交給它（它等回合結束後自己重啟並回報）。
    if kage_can_take_over; then
        HANDOFF_PID=$(kage_main_pid)
        if kage_hand_off "$REV"; then
            echo "handed off to kage (pid ${HANDOFF_PID}) for a graceful restart"
            echo "=== deploy done (handed off) $(date -Iseconds) ==="
            exit 0
        fi
        tg_notify "⚠️ /deploy: kage 沒有接手重啟（等了 ${KAGE_HANDOFF_WAIT:-60} 秒），改成直接重啟——在跑的回合會被中斷"
    fi
    tg_notify "✅ /deploy: build 完成（develop@${REV}），重啟 kage 中…"
    $KAGE_SYSTEMCTL restart kage
    sleep 3
    if $KAGE_SYSTEMCTL is-active --quiet kage; then
        tg_notify "🟢 /deploy 完成 — kage 已用 develop@${REV} 重啟"
    else
        tg_notify "🔴 /deploy: 重啟後 kage 未 active — 請跑 $KAGE_SYSTEMCTL status kage"
    fi
    echo "=== deploy done $(date -Iseconds) ==="
} >>"$LOG" 2>&1
