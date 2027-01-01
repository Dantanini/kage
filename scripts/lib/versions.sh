#!/bin/bash

# 碎片路徑格式（相對 repo 根）。改這裡要一起改 build.rs 與 startup_notify::fragment_version。
FRAG_RE='^changelog\.d/v[0-9]+\.[0-9]+\.[0-9]+-[a-z0-9][a-z0-9-]*\.md$'

# frag_version <路徑或檔名> → 0.0.N
frag_version() {
    basename "$1" | sed -E 's/^v([0-9]+\.[0-9]+\.[0-9]+)-.*/\1/'
}

# _max_of_stdin：從 stdin 的版號裡取最大（sort -V，比數字不比位置）
# 每個函式都不讓 pipefail 往外炸：缺檔／沒有符合的行＝空輸出，不是錯誤。
_max_of_stdin() {
    { grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' || true; } | sort -V | tail -1
}

# max_version_at_ref <ref> → 該 commit 上的最大版號
max_version_at_ref() {
    local ref="$1"
    {
        { git show "$ref:CHANGELOG.md" 2>/dev/null | grep '^## v' | awk '{print $2}' | sed 's/^v//'; } || true
        { git ls-tree --name-only "$ref" changelog.d/ 2>/dev/null | grep -E "$FRAG_RE" | while read -r f; do frag_version "$f"; done; } || true
        { git show "$ref:Cargo.toml" 2>/dev/null | grep -m1 '^version = ' | cut -d'"' -f2; } || true
    } | _max_of_stdin
}

# max_version_worktree → 目前工作目錄（含還沒 commit 的碎片）的最大版號
max_version_worktree() {
    {
        if [ -f CHANGELOG.md ]; then { grep '^## v' CHANGELOG.md | awk '{print $2}' | sed 's/^v//'; } || true; fi
        if [ -d changelog.d ]; then
            for f in changelog.d/*.md; do
                [ -e "$f" ] || continue
                if echo "$f" | grep -qE "$FRAG_RE"; then frag_version "$f"; fi
            done
        fi
        if [ -f Cargo.toml ]; then { grep -m1 '^version = ' Cargo.toml | cut -d'"' -f2; } || true; fi
    } | _max_of_stdin
}

# open_pr_fragments → 每行「PR號<TAB>分支<TAB>碎片路徑」，涵蓋所有 OPEN PR 的 diff 裡的碎片。
# gh 不可用（沒裝、沒登入、沒網路）→ 回傳非 0，呼叫端自己決定要怎麼大聲說。
open_pr_fragments() {
    command -v gh >/dev/null 2>&1 || return 1
    local json
    json=$(gh pr list --state open --limit 200 --json number,headRefName,files 2>/dev/null) || return 1
    printf '%s' "$json" | python3 -c '
import json, re, sys
pat = re.compile(sys.argv[1])
for p in json.load(sys.stdin):
    for f in p.get("files") or []:
        if pat.match(f.get("path", "")):
            print(p["number"], p["headRefName"], f["path"], sep="\t")
' "$FRAG_RE" || return 1
}
