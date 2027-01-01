#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib/versions.sh
source "$SCRIPT_DIR/lib/versions.sh"

SLUG=""
BASE_REF="origin/develop"
while [ $# -gt 0 ]; do
    case "$1" in
        --new) SLUG="${2:?--new 需要 slug}"; shift 2 ;;
        -h|--help) sed -n 2,9p "$0"; exit 0 ;;
        *) BASE_REF="$1"; shift ;;
    esac
done
if [ -n "$SLUG" ] && ! echo "changelog.d/v0.0.0-$SLUG.md" | grep -qE "$FRAG_RE"; then
    echo "slug 只能用小寫英數與連字號（開頭不能是連字號）：$SLUG" >&2
    exit 2
fi

TMP=$(mktemp)
{
    if git rev-parse --verify -q "$BASE_REF" >/dev/null 2>&1; then
        max_version_at_ref "$BASE_REF"
    else
        echo "⚠ 找不到 $BASE_REF，只看工作目錄與 OPEN PR" >&2
    fi
    max_version_worktree
    if OPEN=$(open_pr_fragments); then
        printf '%s\n' "$OPEN" | awk -F'\t' 'NF==3{print $3}' | while read -r p; do frag_version "$p"; done
    else
        echo "⚠ 查不到 OPEN PR（gh 不可用或沒登入）——發的號可能跟開著的 PR 撞，閘門會再查一次。" >&2
    fi
} > "$TMP" || true
MAX=$(_max_of_stdin < "$TMP")
rm -f "$TMP"
MAX="${MAX:-0.0.0}"
NEXT=$(echo "$MAX" | awk -F. '{printf "%d.%d.%d", $1, $2, $3 + 1}')

if [ -z "$SLUG" ]; then
    echo "$NEXT"
    exit 0
fi
mkdir -p changelog.d
OUT="changelog.d/v$NEXT-$SLUG.md"
if [ -e "$OUT" ]; then
    echo "已存在：$OUT" >&2
    exit 1
fi
printf '## v%s - %s\n\n- \n' "$NEXT" "$(TZ=Asia/Taipei date +%F)" > "$OUT"
echo "$OUT"
