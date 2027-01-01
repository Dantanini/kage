#!/bin/bash
set -uo pipefail

WT="${1:-}"
BASE="${2:-origin/develop}"
if [ -z "$WT" ] || [ ! -d "$WT" ]; then
    echo "usage: verify_pr.sh <worktree> [base-ref]" >&2
    exit 2
fi
cd "$WT" || exit 2

export PATH="$PATH:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
PY="${KAGE_VERIFY_PYTHON:-python3}"
LOGS="$(mktemp -d "${TMPDIR:-/tmp}/verify_pr.XXXXXX")"
BIN="$CARGO_TARGET_DIR/release/kage"
RELEASE_TARGET="${KAGE_RELEASE_CHECK_TARGET:-$PWD/target-worktree}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib/heavy.sh
source "$SCRIPT_DIR/lib/heavy.sh"

if ! heavy_lock; then
    echo "✗ verify_pr: 等不到重工作的鎖（$HEAVY_LOCK）——別的重工作還在跑，這次沒驗" >&2
    branch="$(git symbolic-ref --short HEAD 2>/dev/null || echo "")"
    printf '{"ok":false,"lock":"timeout","branch":"%s","logs":"%s"}\n' "$branch" "$LOGS"
    exit 1
fi

mtime() { stat -c %Y "$1" 2>/dev/null || echo none; }

# 跑一步：log 寫檔，失敗時把尾巴印到 stderr（工作清單會把它丟回給模型）。
step() {
    local name="$1"; shift
    heavy_wait_pressure
    echo "▶ $name: $*" >&2
    "${HEAVY_NICE[@]}" "$@" > "$LOGS/$name.log" 2>&1
    local code=$?
    echo "  $name exit=$code" >&2
    if [ "$code" -ne 0 ]; then
        echo "---- $name（最後 60 行）----" >&2
        tail -n 60 "$LOGS/$name.log" >&2
    fi
    return "$code"
}

# 專用 target 先建好並寫上標準的快取標記。cargo 只在「自己建立」target 時寫 CACHEDIR.TAG；
# 資料夾若先由別的動作建好（例如先複製一份快取進去），cargo 之後永遠不補，夜間清理
# （cleanup_build_cache.py）認不出來就整個保留。已有標記不動；有東西卻看不出是 cargo 輸出的
# 不標（備份與清理工具會把有標記的資料夾當成可丟的）。寫不成只警告，不影響驗證結果。
tag_cargo_target() {
    local dir="$1" tag="$1/CACHEDIR.TAG"
    if [ -L "$tag" ] || [ -s "$tag" ]; then return 0; fi
    if mkdir -p "$dir" \
        && { [ -f "$dir/.rustc_info.json" ] \
            || [ -n "$(find "$dir/" -mindepth 2 -maxdepth 2 -name .fingerprint -print -quit)" ] \
            || [ -z "$(find "$dir/" -mindepth 1 -maxdepth 1 ! -name CACHEDIR.TAG -print -quit)" ]; } \
        && printf '%s\n' "Signature: 8a477f597d28d172789f06886806bc55" \
            "# This file is a cache directory tag created by kage scripts/verify_pr.sh." \
            "# For information about cache directory tags see https://bford.info/cachedir/" > "$tag"; then
        return 0
    fi
    echo "⚠ verify_pr: $dir 沒有寫上 CACHEDIR.TAG（建不了，或裡面不像 cargo 的輸出），夜間清理會跳過它" >&2
}

before="$(mtime "$BIN")"

[ -d src ] && find src -name '*.rs' -exec touch {} +
[ -f build.rs ] && touch build.rs
HERE="$(pwd -P)"

# 除錯符號只影響測試子程序；不改 test 的斷言、溢位檢查或 release 設定。
# 需要原有完整符號時，可用 CARGO_PROFILE_TEST_DEBUG=2 執行本腳本。
step cargo_test env CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}" cargo test; cargo_exit=$?
# 核對編的是這棵樹：一定要有「Compiling kage … (<這份 checkout>)」。沒有＝cargo 拿了
# 別棵樹（或舊的）執行檔，測試結果不算數。
compiled_here=false
if grep -qF " ($HERE)" <(grep -E '^[[:space:]]*Compiling kage v' "$LOGS/cargo_test.log"); then
    compiled_here=true
else
    echo "✗ cargo_test.log 沒有「Compiling kage … ($HERE)」——跑的不是這棵樹編出來的測試，結果不算數" >&2
    grep -E '^[[:space:]]*Compiling kage v' "$LOGS/cargo_test.log" | head -n 3 >&2 || true
fi
cargo_tests="$(grep -oE '^test result: [a-zA-Z]+\. [0-9]+ passed' "$LOGS/cargo_test.log" \
    | grep -oE '[0-9]+ passed' | grep -oE '[0-9]+' | awk '{s+=$1} END {print s+0}')"

step pytest "$PY" -m pytest tests/ -q; pytest_exit=$?
pytest_passed="$(grep -oE '[0-9]+ passed' "$LOGS/pytest.log" | tail -n 1 | grep -oE '[0-9]+')"
pytest_passed="${pytest_passed:-0}"

tag_cargo_target "$RELEASE_TARGET"
step release_lib env CARGO_TARGET_DIR="$RELEASE_TARGET" cargo build --release --lib; release_lib_exit=$?
step check_bin env CARGO_TARGET_DIR="$RELEASE_TARGET" cargo check --release --bin kage; check_bin_exit=$?

after="$(mtime "$BIN")"
if [ "$before" = "$after" ]; then binary_unchanged=true; else
    binary_unchanged=false
    echo "✗ $BIN 的 mtime 變了（$before → $after）——線上執行檔被換掉了" >&2
fi

step version_gate bash scripts/check_version_bump.sh "$BASE"; version_gate_exit=$?

# ---- cargo-mutants（只測這次改到的函式）----
MUT_MODE="${KAGE_VERIFY_MUTANTS:-gate}"
MUT_BUDGET="${KAGE_VERIFY_MUTANTS_BUDGET:-3600}"
MUT_TARGET="${KAGE_MUTANTS_TARGET_DIR:-$PWD/target-mutants}"
mutants_status=off; mutants_exit=-1
mutants_caught=0; mutants_missed=0; mutants_unviable=0; mutants_timeout=0
mutants_isolation=nice; mutants_yield=none; mutants_yield_waited=0
mutants_total=0; mutants_shard=""; mutants_target_cleaned=false

# 讓路：有家人在講話就等，最多 KAGE_VERIFY_YIELD_MAX 秒
yield_to_family() {
    local max="${KAGE_VERIFY_YIELD_MAX:-1800}" poll="${KAGE_VERIFY_YIELD_POLL:-60}"
    local data="${KAGE_DATA_DIR:-$HOME/kage-data}" reason
    while reason="$(bash "$SCRIPT_DIR/activity_probe.sh" --data-dir "$data" --window 600 2> /dev/null)"; do
        if [ "$mutants_yield_waited" -ge "$max" ]; then
            mutants_yield=timed_out
            echo "▶ mutants: 已讓路 ${mutants_yield_waited}s（上限），照跑" >&2
            return
        fi
        mutants_yield=waited
        echo "▶ mutants: 讓路（$reason），${poll}s 後再看" >&2
        sleep "$poll"
        mutants_yield_waited=$((mutants_yield_waited + poll))
    done
}
# grep -c 沒有符合時會印 0 但離開碼 1——不能接 `|| echo 0`（會印兩個 0）。
count() { if [ -f "$1" ]; then grep -c . "$1"; else echo 0; fi; return 0; }
if [ "$MUT_MODE" != off ]; then
    if [ "$cargo_exit" -ne 0 ]; then
        mutants_status=skipped_tests_red
        echo "▶ mutants: 略過（cargo test 沒過）" >&2
    elif ! git diff "$BASE"...HEAD -- '*.rs' > "$LOGS/mutants.diff" 2> "$LOGS/mutants_diff.err"; then
        mutants_status=error
        echo "✗ mutants: 取不到 $BASE...HEAD 的 diff" >&2
        cat "$LOGS/mutants_diff.err" >&2
    elif [ ! -s "$LOGS/mutants.diff" ]; then
        mutants_status=no_rust_changes
        echo "▶ mutants: 沒有改到 .rs，略過" >&2
    else
        yield_to_family
        mutants_total="$(CARGO_TARGET_DIR="$MUT_TARGET" cargo mutants --list --in-diff "$LOGS/mutants.diff" 2> "$LOGS/mutants_list.err" | grep -c . || true)"
        mutants_total="${mutants_total:-0}"
        MUT_MAX="${KAGE_VERIFY_MUTANTS_MAX:-60}"
        shard_args=()
        if [ "$mutants_total" -gt "$MUT_MAX" ]; then
            nshard=$(( (mutants_total + MUT_MAX - 1) / MUT_MAX ))
            k="${KAGE_VERIFY_MUTANTS_SHARD:-0}"
            mutants_shard="$k/$nshard"
            shard_args=(--shard "$mutants_shard" --sharding round-robin)
            echo "▶ mutants: 共 $mutants_total 個 > $MUT_MAX，只跑第 $mutants_shard 片（其他片：KAGE_VERIFY_MUTANTS_SHARD=1..$((nshard - 1))）" >&2
        fi
        tag_cargo_target "$MUT_TARGET"
        stamp="$LOGS/.mutants_start"; : > "$stamp"
        heavy_wait_pressure
        echo "▶ mutants: cargo mutants --in-diff（nice/ionice，時限 ${MUT_BUDGET}s，target $MUT_TARGET）" >&2
        CARGO_TARGET_DIR="$MUT_TARGET" "${HEAVY_NICE[@]}" timeout --signal=INT --kill-after=60 "$MUT_BUDGET" \
            cargo mutants --in-diff "$LOGS/mutants.diff" --output "$LOGS" --no-shuffle -j 1 "${shard_args[@]}" \
            > "$LOGS/mutants.log" 2>&1
        mutants_exit=$?
        # 清本次暫存：被時限砍掉時 cargo-mutants 的原始碼副本會留在 TMPDIR
        find "${TMPDIR:-/tmp}" -maxdepth 1 -name 'cargo-mutants-*' -newer "$stamp" \
            -exec rm -rf {} + 2> /dev/null || true
        # target-mutants 太大就整個清；共用 target（線上執行檔在裡面）絕不刪
        MUT_TARGET_MAX="${KAGE_MUTANTS_TARGET_MAX_BYTES:-5368709120}"
        if [ -d "$MUT_TARGET" ] && [ "$(realpath "$MUT_TARGET")" != "$(realpath "$CARGO_TARGET_DIR")" ] \
            && [ "$(realpath "$MUT_TARGET")" != / ]; then
            size="$(du -sb "$MUT_TARGET" 2> /dev/null | cut -f1)"
            if [ "${size:-0}" -gt "$MUT_TARGET_MAX" ]; then
                echo "▶ mutants: $MUT_TARGET ${size} bytes > $MUT_TARGET_MAX，清掉" >&2
                rm -rf "$MUT_TARGET" && mutants_target_cleaned=true
            fi
        fi
        echo "  mutants exit=$mutants_exit" >&2
        out="$LOGS/mutants.out"
        mutants_caught="$(count "$out/caught.txt")"
        mutants_missed="$(count "$out/missed.txt")"
        mutants_unviable="$(count "$out/unviable.txt")"
        mutants_timeout="$(count "$out/timeout.txt")"
        # cargo-mutants 離開碼：0 全抓到、2 有 missed、3 有逾時、4 乾淨樹測試就不過
        case "$mutants_exit" in
            0|2|3) mutants_status=ran ;;
            4) mutants_status=baseline_failed ;;
            124|130|137) mutants_status=budget ;;
            *) mutants_status=error ;;
        esac
        if [ "$mutants_status" = baseline_failed ] || [ "$mutants_status" = error ]; then
            echo "---- mutants（最後 40 行）----" >&2
            tail -n 40 "$LOGS/mutants.log" >&2
        fi
        echo "  mutants caught=$mutants_caught missed=$mutants_missed unviable=$mutants_unviable timeout=$mutants_timeout" >&2
    fi
fi
mutants_ok=true
if [ "$mutants_missed" -gt 0 ] || [ "$mutants_status" = baseline_failed ] || [ "$mutants_status" = error ]; then
    mutants_ok=false
fi

branch="$(git symbolic-ref --short HEAD 2>/dev/null || echo "")"
pr="$(gh pr view "$branch" --json number,state -q 'select(.state=="OPEN") | .number' 2>"$LOGS/gh.log" || true)"
if ! [[ "$pr" =~ ^[0-9]+$ ]]; then
    pr=null
    echo "✗ 分支 $branch 沒有 OPEN 的 PR" >&2
fi

# 沒被抓到的突變放在輸出最尾巴：工作清單只留尾端 4000 字丟回給模型。
if [ "$mutants_missed" -gt 0 ]; then
    echo "---- 沒被測試抓到的突變 ${mutants_missed} 個（補測試讓它們變紅；真的等價就寫進 .cargo/mutants.toml 的 exclude_re 並說明）----" >&2
    head -n 40 "$LOGS/mutants.out/missed.txt" >&2
fi

mutants_gate=true
if [ "$MUT_MODE" = gate ] && [ "$mutants_ok" = false ]; then mutants_gate=false; fi

ok=false
if [ "$cargo_exit" -eq 0 ] && [ "$compiled_here" = true ] && [ "$pytest_exit" -eq 0 ] && [ "$release_lib_exit" -eq 0 ] \
    && [ "$check_bin_exit" -eq 0 ] && [ "$binary_unchanged" = true ] \
    && [ "$version_gate_exit" -eq 0 ] && [ "$pr" != null ] && [ "$mutants_gate" = true ]; then
    ok=true
fi

printf '{"ok":%s,"cargo_exit":%d,"compiled_here":%s,"cargo_tests":%d,"pytest_exit":%d,"pytest_passed":%d,"release_lib_exit":%d,"check_bin_exit":%d,"binary_unchanged":%s,"version_gate_exit":%d,"mutants":"%s","mutants_status":"%s","mutants_exit":%d,"mutants_caught":%d,"mutants_missed":%d,"mutants_unviable":%d,"mutants_timeout":%d,"mutants_ok":%s,"mutants_isolation":"%s","mutants_yield":"%s","mutants_yield_waited":%d,"mutants_total":%d,"mutants_shard":"%s","mutants_target_cleaned":%s,"lock":"held","psi_waited":%d,"pr":%s,"branch":"%s","logs":"%s"}\n' \
    "$ok" "$cargo_exit" "$compiled_here" "$cargo_tests" "$pytest_exit" "$pytest_passed" "$release_lib_exit" \
    "$check_bin_exit" "$binary_unchanged" "$version_gate_exit" "$MUT_MODE" "$mutants_status" "$mutants_exit" \
    "$mutants_caught" "$mutants_missed" "$mutants_unviable" "$mutants_timeout" "$mutants_ok" \
    "$mutants_isolation" "$mutants_yield" "$mutants_yield_waited" "$mutants_total" "$mutants_shard" \
    "$mutants_target_cleaned" "$HEAVY_PSI_WAITED" \
    "$pr" "$branch" "$LOGS"

[ "$ok" = true ]
