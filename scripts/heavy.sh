#!/bin/bash
# heavy.sh — 手動跑重工作的唯一入口：一次一個、低優先、限 2 核、記憶體壓力高先等。
#
# 用法: scripts/heavy.sh <指令…>
#   scripts/heavy.sh cargo test
#   scripts/heavy.sh env CARGO_TARGET_DIR=/path/to/kage/target-worktree cargo check --release --bin kage
#   scripts/heavy.sh cp -a target/release target-worktree/
# 離開碼: 指令自己的；等不到鎖＝75；沒給指令＝2。
# 規矩與環境變數見 scripts/lib/heavy.sh。重工作只在 kage.service 裡跑——
# 不准 systemd-run --user。
set -uo pipefail
if [ $# -eq 0 ]; then
    echo "usage: heavy.sh <command…>" >&2
    exit 2
fi
# shellcheck source=lib/heavy.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/heavy.sh"
if ! heavy_lock; then
    echo "✗ heavy: 等不到重工作的鎖（$HEAVY_LOCK）——別的重工作還在跑，沒有執行：$*" >&2
    exit 75
fi
heavy_wait_pressure
exec "${HEAVY_NICE[@]}" "$@"
