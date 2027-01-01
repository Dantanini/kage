#!/bin/bash
# pr.sh — Open PR with --base develop enforced, then run the review gate
#         (scripts/pr_gate.py); its exit code is this script's exit code.
# Usage: scripts/pr.sh [--dry-run] [--branch <name>] [-- <extra gh args>]
#
# --dry-run:        Print what would be run, don't execute
# --branch <name>:  Override branch detection (for testing)
# Extra args after -- are forwarded to gh pr create.

set -euo pipefail

DRY_RUN=false
BRANCH=""
GH_ARGS=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run)
            DRY_RUN=true
            shift
            ;;
        --branch)
            BRANCH="$2"
            shift 2
            ;;
        --)
            shift
            GH_ARGS=("$@")
            break
            ;;
        *)
            GH_ARGS+=("$1")
            shift
            ;;
    esac
done

# Detect branch if not overridden
if [ -z "$BRANCH" ]; then
    BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null)
fi

# Block PRs from protected branches
PROTECTED="main develop"
for p in $PROTECTED; do
    if [ "$BRANCH" = "$p" ]; then
        echo "❌ 禁止從 $BRANCH 開 PR。請切到 feature branch。"
        exit 1
    fi
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
bash "$SCRIPT_DIR/check_version_bump.sh" "origin/develop"

# Privacy gate: refuse before anything is pushed or a PR is created when the
# branch's commits (added lines, messages, file names), the branch name or the
# caller-supplied title/body contain household names, account ids or terms
# from the local list (read at run time from the data dir, never from the
# repo). See privacy_gate.py.
SCAN_FLAGS=()
if [[ "$DRY_RUN" != true ]]; then
    SCAN_FLAGS+=(--require-scan)
fi
if ! python3 "$SCRIPT_DIR/privacy_gate.py" "${SCAN_FLAGS[@]}" --base origin/develop --branch "$BRANCH" -- "${GH_ARGS[@]}"; then
    echo "❌ 拒絕開 PR：分支含個人識別資訊（見上方清單）。" >&2
    exit 2
fi

# Detect what the caller already supplied
HAS_BODY=false
HAS_TITLE=false
for arg in "${GH_ARGS[@]}"; do
    case "$arg" in
        --body|-b|--body-file|-F|--fill|--fill-first|--fillverbose)
            HAS_BODY=true
            ;;
        --title|-t|--fill|--fill-first|--fillverbose)
            HAS_TITLE=true
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Auto-generate a PR body unless the caller already supplied one
if [ "$HAS_BODY" = false ]; then
    # pr_body.py exits non-zero (and writes to stderr) if the auto-generated
    # body would leak sensitive info — refuse to open the PR in that case.
    if ! BODY=$(python3 "$SCRIPT_DIR/pr_body.py"); then
        echo "❌ 拒絕開 PR：自動生成的 body 含機敏資訊（見上方 stderr）。" >&2
        echo "   修法：改 commit message 或手動傳 --body \"...\"。" >&2
        exit 2
    fi
    GH_ARGS+=("--body" "$BODY")
fi

# Auto-generate a PR title from first commit on branch (vs origin/develop)
if [ "$HAS_TITLE" = false ]; then
    TITLE=""
    if git rev-parse --verify -q origin/develop >/dev/null; then
    # sed -n 1p, not head -1: head quits after one line while git is still writing,
    # git dies of SIGPIPE (141) and pipefail + set -e end the whole script here.
    TITLE=$(git log --reverse --pretty=format:"%s" origin/develop..HEAD 2>/dev/null | sed -n 1p)
    elif git rev-parse --verify -q HEAD >/dev/null; then
        TITLE=$(git log -1 --pretty=format:"%s" 2>/dev/null)
    fi
    if [ -n "$TITLE" ]; then
        GH_ARGS+=("--title" "$TITLE")
    fi
fi

if [ "$DRY_RUN" = true ]; then
    echo "gh pr create --base develop ${GH_ARGS[*]:-}"
    echo "python3 $SCRIPT_DIR/pr_gate.py --pr <PR> --repo $(pwd)"
    exit 0
fi

# Push if needed
if [[ "$(git branch --show-current)" != "$BRANCH" ]]; then
    echo "Refusing to upload a branch other than the one reviewed." >&2
    exit 2
fi
python3 "$SCRIPT_DIR/privacy_gate.py" --require-scan --base origin/develop --branch "$BRANCH" -- "${GH_ARGS[@]}"
git push -u origin "HEAD:refs/heads/$BRANCH"

# Open PR with --base develop enforced — unless this branch already has one
# (re-running pr.sh after fixing review findings is the normal second pass).
PR_BASE=$(gh pr view "$BRANCH" --json state,baseRefName \
    --jq 'select(.state=="OPEN") | .baseRefName' 2>/dev/null || true)
if [ -n "$PR_BASE" ] && [ "$PR_BASE" != "develop" ]; then
    echo "❌ 分支 $BRANCH 已有開到 $PR_BASE 的 PR；只准 develop。先改 base 或關掉它。" >&2
    exit 1
fi
PR_NUM=$(gh pr view "$BRANCH" --json number,state \
    --jq 'select(.state=="OPEN") | .number' 2>/dev/null || true)
if [ -z "$PR_NUM" ]; then
    PR_URL=$(gh pr create --base develop "${GH_ARGS[@]}")
    echo "$PR_URL"
    PR_NUM="${PR_URL##*/}"
else
    echo "PR #$PR_NUM 已開著，只重跑審查。"
fi

python3 "$SCRIPT_DIR/pr_gate.py" --pr "$PR_NUM" --repo "$(pwd)"
