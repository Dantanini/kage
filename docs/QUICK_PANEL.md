# Shared actions for /menu

On Unix, the operator can replace the ordinary menu for **one configured agent** with a shared panel. Other agents keep using their own menu.yaml. Without a quick-panel directory the feature is inactive. No model session is started when rendering the panel, changing pages, or pressing an action.

## Set up

Only install code you trust. The adapter has the service account's privileges. Keep it outside all editable agent repositories. Create a private directory named quick-panel directly under the service data directory. Use mode 0700 for the directory and 0600 for the two files. Use the service account as owner and avoid symlinks. The default adapter needs /usr/bin/python3.

In panel.json, name the agent and the roles with exact chat and user IDs in the service config. Both the agent and the panel must allow the role. The member who opens the card and the member who presses a button can differ. Whole-chat matches are excluded.

```json
{
  "agent": "desk",
  "roles": ["operator", "backup"],
  "pages": {
    "main": {"title": "Desk", "rows": [[["Details", "#details"]]]},
    "details": {"title": "Details", "rows": [[["Status", "status"], ["Back", "#main"]]]}
  }
}
```

Each pair contains a label and a page reference or a fixed action ID. Start at main. Use up to 32 pages, 20 rows per page and three buttons per row. Use 1–32 lowercase ASCII letters, digits or underscores for roles and action IDs.

By default the service runs control.py with two arguments, the verified role and the configured action ID. It uses Python isolated mode, an empty environment, no stdin and / as the working directory. Check the allowed actions in the adapter as well. Never accept arbitrary commands. A minimal read-only example follows.

```python
import sys

role, action = sys.argv[1:]
if role not in {"operator", "backup"} or action != "status":
    raise SystemExit(2)
print("Ready")
```

Return a brief, non-sensitive plain-text result on stdout (up to 3000 UTF-8 bytes). Everyone in the chat can see it. The service gives up after 12 seconds and never retries a write. If a result is unclear, check the target before trying again.

## Native adapter

To use a compiled adapter, install the executable as `quick-panel/control` with mode 0700 and set the top-level field `"adapter": "native"` in panel.json. The executable receives the same two arguments, environment, time limit and output rules. Its path is fixed. Set-ID files and symlinks are rejected. A failed or missing native adapter never triggers a second attempt via Python.

To switch back, keep control.py in place and remove the adapter field or set it to `"python"`. Changing the selection invalidates existing keyboards. Reopen /menu.

## Operation

Open /menu in the bound topic. A press consumes the current keyboard, then refreshes the same message. Each keyboard expires after five minutes or a restart. If a refresh fails, reopen /menu. The adapter should also guard against repeats across separate messages. Existing ordinary menu cards retain their original actions and checks. Remove the quick-panel directory from the data directory to revert to ordinary menus.
