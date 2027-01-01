# shellcheck shell=bash
# scripts/lib/heavy.sh — 重工作（cargo test／build／check --release／mutants／複製 target）的共同規矩。
# 由 scripts/heavy.sh 與 scripts/verify_pr.sh source。
#
# Run resource-intensive tasks serially in the service cgroup.
#   1. 重工作留在呼叫者自己的 cgroup（kage.service，6G 上限），絕不 systemd-run --user
#   2. 同時只跑一個：全機一把 flock（KAGE_HEAVY_LOCK）
#   3. nice -n 19、ionice -c3、CARGO_BUILD_JOBS=2（呼叫者可再調低）
#   4. 開跑前看記憶體壓力（PSI），some avg10 超過門檻就等
#
# 環境: KAGE_HEAVY_LOCK       鎖檔，預設 ~/.cache/kage/heavy.lock
#       KAGE_HEAVY_LOCK_WAIT  等鎖幾秒，預設 3600
#       KAGE_HEAVY_LOCK_REPORT 等鎖時每幾秒再印一次誰拿著鎖，預設 300
#       KAGE_PSI_FILES        要看的 PSI 檔（空白分隔），預設全機＋kage.service
#       KAGE_PSI_MAX          some avg10 門檻（%），預設 20
#       KAGE_PSI_POLL／KAGE_PSI_WAIT_MAX  每幾秒看一次（120）／最多等幾秒（1800，等滿照跑）

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
HEAVY_NICE=(nice -n 19 ionice -c3)
HEAVY_LOCK="${KAGE_HEAVY_LOCK:-$HOME/.cache/kage/heavy.lock}"
HEAVY_PSI_WAITED=0
# 拿鎖的人留給等鎖的人看的記錄（四行：pid、拿到的時間、目錄、指令前 80 字）。
HEAVY_HOLDER="$HEAVY_LOCK.holder"
HEAVY_WHAT="${0##*/} $*"

# 拿全機那把鎖（fd 9，持有到呼叫者結束）。已經在鎖裡（巢狀呼叫）就直接過。
# 回傳 0＝拿到，1＝等到時限還沒拿到。
heavy_lock() {
    if [ "${KAGE_HEAVY_HELD:-}" = "$HEAVY_LOCK" ]; then return 0; fi
    mkdir -p "$(dirname "$HEAVY_LOCK")" 2> /dev/null
    exec 9>> "$HEAVY_LOCK" || return 1
    if ! flock -n 9; then
        local wait="${KAGE_HEAVY_LOCK_WAIT:-3600}" every="${KAGE_HEAVY_LOCK_REPORT:-300}" left slice
        echo "▶ heavy: 有別的重工作在跑（$HEAVY_LOCK），等它跑完（最多 ${wait}s）" >&2
        heavy_holder_line >&2 || true
        if [[ "$wait" =~ ^(0|[1-9][0-9]*)$ && "$every" =~ ^[1-9][0-9]*$ ]]; then
            # 分段等，段與段之間再印一次誰拿著鎖；各段加起來就是原本的時限。
            left=$wait
            while :; do
                slice=$((left < every ? left : every))
                flock -w "$slice" 9 && break
                left=$((left - slice))
                [ "$left" -gt 0 ] || return 1
                heavy_holder_line "已等 $((wait - left))s，" >&2 || true
            done
        else
            # 時限或間隔不是十進位整數秒（例如 0.5、間隔 0）就不分段：一次等到底，只是中途不再印。
            # 沒選擇四捨五入後分段——那會改掉呼叫者指定的時限。
            flock -w "$wait" 9 || return 1
        fi
    fi
    export KAGE_HEAVY_HELD="$HEAVY_LOCK"
    heavy_note_holder || true
    return 0
}

# 記下自己拿著鎖。只是給等的人看的：寫不進去就安靜略過，不能讓重工作因此失敗。
# 放鎖時不清——呼叫者最後多半 exec 成別的程式，沒有機會清；過期由讀的那邊判斷。
# 這個和下面的 heavy_holder_line 都整個包在子 shell 裡（函式本體用小括號）：
# bash 展開出錯時會連呼叫它的 heavy_lock 一起中斷，外面的腳本會當成拿到鎖繼續跑。
heavy_note_holder() (
    what="${HEAVY_WHAT//[[:cntrl:]]/ }"
    printf '%s\n%s\n%s\n%s\n' "$$" "$(date +%s)" "${PWD//[[:cntrl:]]/ }" "${what:0:80}" > "$HEAVY_HOLDER"
) 2> /dev/null

# 印一行「誰拿著鎖」（$1＝接在前面的話）。
heavy_holder_line() (
    pid="" at="" cwd="" what=""
    { read -r pid; read -r at; read -r cwd; read -r what; } 2> /dev/null < "$HEAVY_HOLDER"
    # 記錄算數的條件是那個 pid 現在還開著這把鎖（fd 9 指向鎖檔），不是只看 pid 還活著：
    # pid 會被別的程序重用，拿鎖的人也可能沒留記錄，那時檔裡是上一個人的。
    # 不成立就只說看不出來，不印舊內容。
    if [[ "$pid" =~ ^[0-9]+$ && "$at" =~ ^[0-9]+$ ]] && [ "/proc/$pid/fd/9" -ef "$HEAVY_LOCK" ]; then
        echo "▶ heavy: ${1:-}拿鎖的是 pid $pid（$(date -d "@$at" '+%H:%M:%S') 開始，已 $((($(date +%s) - 10#$at) / 60)) 分）：$what［$cwd］"
    else
        echo "▶ heavy: ${1:-}看不出是誰拿著鎖（沒有記錄，或留記錄的程序已經不在）"
    fi
)

# 印出目前最高的 some avg10（讀不到的檔跳過；全讀不到印 0）
heavy_psi_max() {
    local f files="${KAGE_PSI_FILES:-/proc/pressure/memory /sys/fs/cgroup/system.slice/kage.service/memory.pressure}"
    for f in $files; do
        [ -r "$f" ] && sed -n 's/^some avg10=\([0-9.]*\).*/\1/p' "$f"
    done | awk 'BEGIN {m = 0} {if ($1 + 0 > m) m = $1 + 0} END {print m}'
}

# 記憶體壓力高就等；等滿 KAGE_PSI_WAIT_MAX 照跑。累計等的秒數在 HEAVY_PSI_WAITED。
heavy_wait_pressure() {
    local max="${KAGE_PSI_WAIT_MAX:-1800}" poll="${KAGE_PSI_POLL:-120}" lim="${KAGE_PSI_MAX:-20}" waited=0 p
    while p="$(heavy_psi_max)"; awk -v p="$p" -v l="$lim" 'BEGIN {exit !(p > l)}'; do
        if [ "$waited" -ge "$max" ]; then
            echo "▶ heavy: 記憶體壓力 ${p}% 還是高，已等 ${waited}s（上限），照跑" >&2
            break
        fi
        echo "▶ heavy: 記憶體壓力 some avg10=${p}% > ${lim}%，${poll}s 後再看" >&2
        sleep "$poll"
        waited=$((waited + poll))
    done
    HEAVY_PSI_WAITED=$((HEAVY_PSI_WAITED + waited))
}

