#!/bin/bash
# voice_setup.sh — 建／補語音進出用的 venv（faster-whisper＋edge-tts），不用 sudo。
#
# 用法: scripts/voice_setup.sh [venv 目錄]   (預設 $KAGE_V3_DATA_DIR/voice/venv，未設則 ~/kage-data/voice/venv)
# 可重跑：已裝好就只做自我檢查。最後一行印 ok 才算好。
# kage 設定 voice.venv 沒寫時就找這個預設位置。ffmpeg 要在 PATH（kage.service 的 PATH 含 ~/.local/bin）。
set -euo pipefail

DATA_DIR="${KAGE_V3_DATA_DIR:-$HOME/kage-data}"
VENV="${1:-$DATA_DIR/voice/venv}"

command -v ffmpeg >/dev/null || { echo "缺 ffmpeg（轉 OGG/Opus 與解碼都要用）" >&2; exit 1; }
if [ ! -x "$VENV/bin/python" ]; then
    mkdir -p "$(dirname "$VENV")"
    python3 -m venv "$VENV"
fi
"$VENV/bin/pip" install -q "faster-whisper>=1.2,<2" "edge-tts>=7,<8" numpy
"$VENV/bin/python" -I -c "import faster_whisper, edge_tts, numpy" 
[ -x "$VENV/bin/edge-tts" ] || { echo "edge-tts 執行檔不見了：$VENV/bin/edge-tts" >&2; exit 1; }
echo "ok $VENV"
