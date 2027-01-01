#!/usr/bin/env bash
# 讓「Claude Code + Telegram channel」這條 session 也能自動起來、被殺掉會自己回來。
#
# 為什麼要獨立成一個系統服務，而不是掛在 kage 底下：
#   1. kage 掛掉時，診斷 kage 為什麼掛掉的人就是這條 session。如果它是 kage 的
#      子行程，kage 一死它也死，變成循環相依。
#   2. kage 的 MemoryMax=6G 是給 kage 和它的 agent 用的。把這條 session 塞進同一個
#      cgroup，等於兩邊互相排擠。
#   3. systemd 本來就提供開機自啟 + Restart=always，不需要 kage 再實作一次。
#
# 為什麼要包 tmux：Claude Code 互動模式需要一個 pty，systemd 不提供。tmux 補上，
# 附帶好處是隨時可以 `tmux attach -t claude` 進去看它在幹嘛。
#
# 用法：sudo bash scripts/install-claude-channel.sh [--permission-mode <mode>]
set -euo pipefail

PERMISSION_MODE=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --permission-mode) PERMISSION_MODE="$2"; shift 2 ;;
        *) echo "未知參數：$1" >&2; exit 1 ;;
    esac
done

if [[ $EUID -ne 0 ]]; then
    echo "需要 root：sudo bash $0" >&2
    exit 1
fi

CC_USER="${SUDO_USER:-}"
if [[ -z "$CC_USER" || "$CC_USER" == "root" ]]; then
    echo "抓不到原始使用者（SUDO_USER 是空的或 root）。請用 sudo 從一般帳號跑。" >&2
    exit 1
fi

CC_HOME="$(getent passwd "$CC_USER" | cut -d: -f6)"
CC_GROUP="$(id -gn "$CC_USER")"
CLAUDE_BIN="$CC_HOME/.local/bin/claude"
TMUX_BIN="$(command -v tmux)"
CHANNEL="plugin:telegram@claude-plugins-official"
# 守衛腳本住在 kage repo 裡，unit 檔要用絕對路徑指到它。
GUARD="$(cd "$(dirname "$0")" && pwd)/lib/assert-single-consumer.sh"

[[ -x "$CLAUDE_BIN" ]] || { echo "✗ 找不到 $CLAUDE_BIN" >&2; exit 1; }
[[ -n "$TMUX_BIN"   ]] || { echo "✗ 找不到 tmux（sudo apt install tmux）" >&2; exit 1; }
[[ -f "$GUARD"      ]] || { echo "✗ 找不到單一消費者守衛 $GUARD" >&2; exit 1; }

# --continue：接續這個目錄下最近一次的對話。被 OOM 殺掉後重開，接回去的就是
# 被殺掉的那條，脈絡不會斷。
CLAUDE_ARGS="--channels $CHANNEL --continue"
if [[ -n "$PERMISSION_MODE" ]]; then
    CLAUDE_ARGS="$CLAUDE_ARGS --permission-mode $PERMISSION_MODE"
fi

echo "使用者   : $CC_USER"
echo "指令     : claude $CLAUDE_ARGS"
echo "工作目錄 : $CC_HOME"
echo

cat > /etc/systemd/system/claude-channel.service <<UNIT
[Unit]
Description=Claude Code — Telegram channel session
After=network-online.target
Wants=network-online.target

[Service]
Type=forking
User=$CC_USER
Group=$CC_GROUP
WorkingDirectory=$CC_HOME
Environment=HOME=$CC_HOME
Environment=PATH=$CC_HOME/.local/bin:$CC_HOME/.npm-global/bin:$CC_HOME/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin
Environment=TERM=xterm-256color
# tmux 提供 pty（Claude Code 互動模式需要）。-d 背景啟動、-s 命名 session，
# 之後 \`tmux attach -t claude\` 就能進去看。
ExecStartPre=/usr/bin/env bash $GUARD claude --channels "Claude channel session"
ExecStart=$TMUX_BIN new-session -d -s claude "$CLAUDE_BIN $CLAUDE_ARGS"
ExecStop=$TMUX_BIN kill-session -t claude
RemainAfterExit=no
Restart=always
RestartSec=15

OOMPolicy=continue
MemoryHigh=3G
MemoryMax=4G
ManagedOOMPreference=avoid

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
echo "→ 已寫入 /etc/systemd/system/claude-channel.service（尚未啟動）"
echo
echo "啟動：sudo systemctl enable --now claude-channel"
echo "進去看：tmux attach -t claude   （離開按 Ctrl-b 再按 d）"
