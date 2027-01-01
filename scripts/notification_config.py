"""Read only the notification settings, without exporting secrets to child processes."""

import os
from pathlib import Path


def notification_settings(token: str = "", chat_id: str = "") -> tuple[str, str]:
    """Prefer explicit values and environment variables over a selected data directory."""
    token = token or os.environ.get("TELEGRAM_BOT_TOKEN", "")
    chat_id = chat_id or os.environ.get("TELEGRAM_ADMIN_ID", "")
    directory = os.environ.get("KAGE_V3_DATA_DIR")
    if not directory or (token and chat_id):
        return token, chat_id

    try:
        lines = (Path(directory) / ".env").read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeError):
        return token, chat_id
    for line in lines:
        key, sep, value = line.partition("=")
        if not sep:
            continue
        value = value.strip().strip("\"'")
        if key.strip() == "TELEGRAM_BOT_TOKEN" and not token:
            token = value
        elif key.strip() == "TELEGRAM_ADMIN_ID" and not chat_id:
            chat_id = value
    return token, chat_id
