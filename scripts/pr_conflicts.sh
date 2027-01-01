#!/bin/bash
set -uo pipefail

BASE_REF="${BASE_REF:-origin/develop}"
if ! git rev-parse --verify -q "$BASE_REF^{commit}" >/dev/null; then
    echo "找不到 $BASE_REF" >&2
    exit 2
fi

ITEMS=("$@")
if [ ${#ITEMS[@]} -eq 0 ]; then
    if ! LIST=$(gh pr list --state open --base develop --limit 200 --json number -q '.[].number' 2>/dev/null); then
        echo "gh 查不到 OPEN PR；請直接給 PR 號或分支" >&2
        exit 2
    fi
    mapfile -t ITEMS < <(printf '%s\n' "$LIST" | grep -E '^[0-9]+$' | sort -n)
fi
if [ ${#ITEMS[@]} -eq 0 ]; then
    echo "沒有 OPEN PR"
    exit 0
fi

cur=$(git rev-parse "$BASE_REF^{commit}")
any=0
for item in "${ITEMS[@]}"; do
    if [[ "$item" =~ ^[0-9]+$ ]]; then
        label="#$item"
        if ! git fetch -q origin "pull/$item/head" 2>/dev/null; then
            echo "$label ⚠ 抓不到 head，跳過"
            any=1
            continue
        fi
        head=$(git rev-parse FETCH_HEAD)
    else
        label="$item"
        if ! head=$(git rev-parse --verify -q "$item^{commit}"); then
            echo "$label ⚠ 不是有效的 ref，跳過"
            any=1
            continue
        fi
    fi
    out=$(git merge-tree --write-tree --name-only --no-messages "$cur" "$head")
    rc=$?
    if [ $rc -eq 0 ]; then
        tree=$(printf '%s\n' "$out" | head -1)
        cur=$(git commit-tree "$tree" -p "$cur" -p "$head" -m "pr_conflicts dry run: $label")
        echo "$label ✅ 可乾淨合"
    elif [ $rc -eq 1 ]; then
        files=$(printf '%s\n' "$out" | tail -n +2 | grep -v '^$' | sort -u | tr '\n' ' ')
        echo "$label ❌ 會撞：${files% }"
        any=1
    else
        echo "$label ⚠ merge-tree 失敗（rc=$rc）"
        any=1
    fi
done
exit $any
