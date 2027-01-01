#!/bin/bash
set -uo pipefail

TARGET="${1:?usage: check_built_version.sh <target-dir>}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib/versions.sh
source "$SCRIPT_DIR/lib/versions.sh"

# 最新一份「有 KAGE_VERSION」的 build script 輸出（舊的 kage-* 資料夾會留著）
OUT=""
for f in $(ls -t "$TARGET"/release/build/kage-*/output 2>/dev/null); do
    if grep -qE '^cargo::?rustc-env=KAGE_VERSION=' "$f"; then OUT="$f"; break; fi
done
if [ -z "$OUT" ]; then
    echo "✗ 找不到 build.rs 的輸出（$TARGET/release/build/kage-*/output）——無法確認版號"
    exit 1
fi

val() { grep -E "^cargo::?rustc-env=$1=" "$OUT" | tail -1 | sed -E "s/^cargo::?rustc-env=$1=//"; }
BUILT="$(val KAGE_VERSION)"
BUILT_ROOT="$(val KAGE_VERSION_ROOT)"
HERE="$(pwd -P)"
WANT="$(max_version_worktree)"
WANT="${WANT:-?}"

echo "built KAGE_VERSION=$BUILT root=${BUILT_ROOT:-?} | changelog max=$WANT repo=$HERE ($OUT)"

bad=0
if [ -z "$BUILT_ROOT" ]; then
    echo "✗ build.rs 輸出沒有 KAGE_VERSION_ROOT（舊版 build.rs？）——不能證明是這份 checkout 算的"
    bad=1
elif [ "$(cd "$BUILT_ROOT" 2>/dev/null && pwd -P || echo "$BUILT_ROOT")" != "$HERE" ]; then
    echo "✗ 版號是另一個資料夾算的：$BUILT_ROOT（這裡是 $HERE）——共用 target 的快取汙染；touch build.rs 後重編"
    bad=1
fi
if [ "$BUILT" != "$WANT" ]; then
    echo "✗ 執行檔版號 $BUILT ≠ changelog 最大值 $WANT"
    bad=1
fi
exit "$bad"
