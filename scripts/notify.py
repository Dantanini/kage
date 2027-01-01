#!/usr/bin/env python3
"""定時通知 — cron 呼叫，發帶按鈕的訊息給 Owner。

用法:
  python3 notify.py morning
  python3 notify.py evening
"""

import json
import sys
import urllib.request

if __name__ == "__main__" and not __package__:
    from notification_config import notification_settings
else:
    from scripts.notification_config import notification_settings

NOTIFICATIONS = {
    "morning": {
        "text": "🌅 早安！要看今天的主線建議嗎？",
        "button_text": "查看今日主線",
        "callback": "morning",
    },
    "evening": {
        "text": "🌙 辛苦了！要整理今天的日結嗎？",
        "button_text": "開始日結",
        "callback": "evening",
    },
}


def send(kind: str):
    notif = NOTIFICATIONS[kind]
    token, admin_id = notification_settings()
    if not token or not admin_id:
        raise RuntimeError("Missing notification settings")
    url = f"https://api.telegram.org/bot{token}/sendMessage"
    data = json.dumps({
        "chat_id": int(admin_id),
        "text": notif["text"],
        "reply_markup": {
            "inline_keyboard": [[{
                "text": notif["button_text"],
                "callback_data": notif["callback"],
            }]]
        },
    }).encode()
    req = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
    urllib.request.urlopen(req, timeout=10)


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in NOTIFICATIONS:
        print(f"用法: python3 notify.py [{'/'.join(NOTIFICATIONS.keys())}]")
        sys.exit(1)

    kind = sys.argv[1]
    try:
        send(kind)
    except Exception as exc:
        print(f"Notification failed ({type(exc).__name__})", file=sys.stderr)
        sys.exit(1)
    print(f"已發送 {kind} 通知")


if __name__ == "__main__":
    main()
