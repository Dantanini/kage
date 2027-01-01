#!/bin/bash
set -euo pipefail

BASE_REF="${1:?usage: check_version_bump.sh <base-ref>}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib/versions.sh
source "$SCRIPT_DIR/lib/versions.sh"

if [ "${KAGE_SKIP_CHANGELOG:-0}" = "1" ]; then
    echo "⏭ KAGE_SKIP_CHANGELOG=1 — version/changelog gate skipped"
    exit 0
fi

if ! git rev-parse --verify -q "$BASE_REF" >/dev/null 2>&1; then
    echo "⚠ base ref $BASE_REF 不存在（shallow checkout？）——無法比對版本，跳過。"
    echo "  真正的守門在 CI version-gate job（fetch-depth: 0）；這裡只可能是本地/測試環境。"
    exit 0
fi

CHANGED=$(git diff --name-only "$BASE_REF...HEAD" 2>/dev/null || true)
TOUCHES_SRC=$(echo "$CHANGED" | grep -cE '^(src/|scripts/)' || true)
if [ "$TOUCHES_SRC" -eq 0 ]; then
    echo "✅ src/ 與 scripts/ 未變動，不要求條目"
    exit 0
fi

ADDED=$(git diff --name-only --diff-filter=A "$BASE_REF...HEAD" -- changelog.d/ 2>/dev/null || true)
FRAGS=$(echo "$ADDED" | grep -E "$FRAG_RE" || true)
BAD=$(echo "$ADDED" | grep -v -E "$FRAG_RE" | grep -v -E '^changelog\.d/README\.md$' | grep -v '^$' || true)

if [ -n "$BAD" ]; then
    echo "❌ changelog.d 裡有檔名格式不對的檔（沒有任何地方會讀它）：" >&2
    echo "$BAD" | sed 's/^/   /' >&2
    echo "   格式：changelog.d/v0.0.N-<小寫英數與連字號>.md" >&2
    exit 1
fi
if [ -z "$FRAGS" ]; then
    echo "❌ 動了 src/ 或 scripts/，但沒有新增 changelog.d 碎片。" >&2
    echo "   沒有條目，重啟通知就是空的——使用者不會知道換了什麼。" >&2
    echo "   發號＋建檔：scripts/next_version.sh --new <slug>" >&2
    echo "   真的沒有行為變更時：KAGE_SKIP_CHANGELOG=1（僅限本地 pr.sh）" >&2
    exit 1
fi

BASE_MAX=$(max_version_at_ref "$BASE_REF")
FAIL=0
SEEN=""
for f in $FRAGS; do
    v=$(frag_version "$f")
    head_ver=$(git show "HEAD:$f" 2>/dev/null | grep -m1 '^## v' | awk '{print $2}' | sed 's/^v//' || true)
    if [ "$head_ver" != "$v" ]; then
        echo "❌ $f 的標題是 v${head_ver:-（沒有 ## v 標題）}，跟檔名 v$v 不一致。" >&2
        FAIL=1
    fi
    HIGHER=$(printf '%s\n%s\n' "$BASE_MAX" "$v" | sort -V | tail -1)
    if [ -n "$BASE_MAX" ] && { [ "$HIGHER" != "$v" ] || [ "$v" = "$BASE_MAX" ]; }; then
        echo "❌ $f 的版號 v$v 沒有大於 $BASE_REF 上的最大版號 v$BASE_MAX——用 scripts/next_version.sh 重新發號。" >&2
        FAIL=1
    fi
    if echo "$SEEN" | grep -qx "$v"; then
        echo "❌ 本 PR 有兩個碎片都叫 v$v。" >&2
        FAIL=1
    fi
    SEEN=$(printf '%s\n%s' "$SEEN" "$v")
done

SELF="${KAGE_SELF_BRANCH:-${GITHUB_HEAD_REF:-$(git rev-parse --abbrev-ref HEAD 2>/dev/null || true)}}"
if OPEN=$(open_pr_fragments); then
    for f in $FRAGS; do
        v=$(frag_version "$f")
        while IFS=$'\t' read -r num branch path; do
            [ -n "$num" ] || continue
            [ "$branch" = "$SELF" ] && continue
            [ "$path" = "$f" ] && continue
            if [ "$(frag_version "$path")" = "$v" ]; then
                echo "❌ v$v 已經被 #$num（$branch 的 $path）用掉——用 scripts/next_version.sh 重新發號。" >&2
                FAIL=1
            fi
        done <<< "$OPEN"
    done
else
    echo "⚠ 查不到 OPEN PR（gh 不可用或沒登入）——跳過「跟別支 PR 撞號」這一項。"
fi

[ "$FAIL" -eq 0 ] || exit 1

if echo "$CHANGED" | grep -qxE 'CHANGELOG\.md|Cargo\.toml|Cargo\.lock'; then
    echo "ℹ 這支 diff 動到 CHANGELOG.md／Cargo.toml／Cargo.lock。2026-10-25 起不用再改它們（版號在碎片檔名）；"
    echo "  若是串接 PR 帶到的祖先舊制 bump，可以忽略。"
fi
echo "✅ version gate: base v${BASE_MAX:-?} → 碎片 $(echo $FRAGS | tr '\n' ' ')"
