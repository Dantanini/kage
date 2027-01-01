#!/usr/bin/env bash
# 守衛：確認某一組 Telegram bot token 現在沒有別的消費者。
#
#
# 三次都是同一句話：**一組 token 同時只能有一個消費者**。所以守衛只寫一份。
#
# 用法：
#   bash assert-single-consumer.sh <執行檔名> <必要參數片段> [人看得懂的名字]
# 例：
#   bash assert-single-consumer.sh claude --channels "Claude channel session"
#
# 為什麼不直接用 `pgrep -f`：因為它會抓到「命令列裡剛好提到那個字串」的 shell
# ——包括呼叫這支守衛的那一行本身。實測 `pgrep -f "definitely-not-running-xyz"`
# 會match到包著它的 bash，也就是說用 pgrep 寫的守衛會永遠誤報、服務永遠起不來。
# 所以改成掃 /proc，要求 argv[0] 的檔名真的是那個執行檔，再看參數。
set -uo pipefail

EXE="${1:?用法: $0 <執行檔名> <必要參數片段> [名稱]}"
NEEDLE="${2:?用法: $0 <執行檔名> <必要參數片段> [名稱]}"
LABEL="${3:-$EXE $NEEDLE}"

found=""
for d in /proc/[0-9]*; do
    pid="${d#/proc/}"
    # 排除自己與自己的父行程（ExecStartPre 外面還包著一層 shell）。
    [ "$pid" = "$$" ] && continue
    [ "$pid" = "$PPID" ] && continue

    # cmdline 是 NUL 分隔的。行程隨時可能消失，讀不到就跳過。
    cmdline=$(tr '\0' '\n' < "$d/cmdline" 2>/dev/null) || continue
    [ -n "$cmdline" ] || continue

    argv0=$(printf '%s\n' "$cmdline" | head -n1)
    # 關鍵：比對 argv[0] 的**檔名**，而不是整條命令列。這樣 `bash -c '... claude
    # --channels ...'` 不會被誤認成 claude 本人。
    [ "$(basename -- "$argv0")" = "$EXE" ] || continue

    # 執行檔對了，再確認參數裡有指定的片段（區分 `claude --channels` 和
    # `claude -p` ——後者不是 channel 消費者）。
    printf '%s\n' "$cmdline" | tail -n +2 | grep -qF -- "$NEEDLE" || continue

    found="$found $pid"
done

if [ -n "$found" ]; then
    echo "✗ 已經有另一個 $LABEL 在跑（pid:$found）。" >&2
    echo "  一組 Telegram bot token 同時只能有一個消費者——現在接上去會把它擠掉，" >&2
    echo "  而且被擠掉的那邊不會報錯，只會安靜地不再收到訊息。這裡中止。" >&2
    echo "  先停掉那個再重試，或確認那正是你要保留的那一個。" >&2
    exit 1
fi

echo "✓ 沒有其他 $LABEL 在跑"
