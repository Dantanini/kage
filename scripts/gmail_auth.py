#!/usr/bin/env python3
"""One-time Gmail consent for kage (read-only). Run by hand.

    python3 scripts/gmail_auth.py --client ~/Downloads/client_secret_XXX.json

Before running (Google Cloud console, in a project you control):
  1. Enable the Gmail API.
  2. OAuth consent screen → set publishing status to **In production**.
     In "Testing" Google expires the refresh token after 7 days.
     An unverified app still works: extra warning page, 100-user cap.
  3. Credentials → Create OAuth client ID → type **Desktop app** → download JSON.

The script prints a link. Open it (phone is fine), sign in, allow. The browser
then goes to http://127.0.0.1:8765/… and shows an error page — that is
expected. Copy that whole address and paste it here; it holds a one-time code,
so the input stays hidden. The refresh token is written to
<data_dir>/gmail-oauth.json (mode 600) and never printed. <data_dir> is
$KAGE_V3_DATA_DIR, or ~/kage-data when unset.

Changing the Google password revokes the token: run this again.
"""
import argparse
import base64
import getpass
import hashlib
import json
import os
import secrets
import ssl
import sys
import urllib.parse
import urllib.request
import warnings
from pathlib import Path

SCOPE = "https://www.googleapis.com/auth/gmail.readonly"
REDIRECT_URI = "http://127.0.0.1:8765"
AUTH_URI = "https://accounts.google.com/o/oauth2/v2/auth"
TOKEN_URI = "https://oauth2.googleapis.com/token"


def default_out():
    return Path(os.environ.get("KAGE_V3_DATA_DIR") or Path.home() / "kage-data") / "gmail-oauth.json"


def load_client(path):
    data = json.loads(Path(path).read_text())
    c = data.get("installed")
    if not c:
        raise SystemExit("這不是「桌面應用程式」OAuth 用戶端的 JSON（要 installed，不是 web）")
    for k in ("client_id", "client_secret"):
        if not c.get(k):
            raise SystemExit(f"用戶端 JSON 缺 {k}")
    return {"client_id": c["client_id"], "client_secret": c["client_secret"],
            "token_uri": c.get("token_uri") or TOKEN_URI}


def new_verifier():
    return secrets.token_urlsafe(64)[:96]


def new_state():
    return secrets.token_urlsafe(16)


def challenge_for(verifier):
    digest = hashlib.sha256(verifier.encode("ascii")).digest()
    return base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


def build_auth_url(client, state, challenge):
    q = {"client_id": client["client_id"], "redirect_uri": REDIRECT_URI, "response_type": "code",
         "scope": SCOPE, "access_type": "offline", "prompt": "consent", "state": state,
         "code_challenge": challenge, "code_challenge_method": "S256"}
    return AUTH_URI + "?" + urllib.parse.urlencode(q)


def parse_redirect(pasted, state):
    pasted = pasted.strip()
    if "://" not in pasted and "=" not in pasted:
        return pasted  # bare code
    q = urllib.parse.parse_qs(urllib.parse.urlparse(pasted).query)
    if "error" in q:
        raise SystemExit(f"Google 回報：{q['error'][0]}")
    if q.get("state", [None])[0] != state:
        raise SystemExit("state 對不上：貼的不是這次授權的網址，請重跑")
    code = q.get("code", [None])[0]
    if not code:
        raise SystemExit("網址裡沒有 code")
    return code


def private_tls():
    # The default context verifies certificates and host names, but it also honors
    # SSLKEYLOGFILE. Session keys on disk would let captured traffic reveal the tokens.
    context = ssl.create_default_context()
    context.keylog_filename = None
    return context


def exchange(client, code, verifier):
    body = urllib.parse.urlencode({
        "grant_type": "authorization_code", "code": code, "redirect_uri": REDIRECT_URI,
        "client_id": client["client_id"], "client_secret": client["client_secret"],
        "code_verifier": verifier}).encode()
    req = urllib.request.Request(client["token_uri"], data=body,
                                 headers={"content-type": "application/x-www-form-urlencoded"})
    with urllib.request.urlopen(req, timeout=20, context=private_tls()) as r:
        return json.loads(r.read())


def credential_from(client, token):
    if not token.get("refresh_token"):
        raise SystemExit("Google 沒給 refresh_token（確認同意畫面有按允許；必要時到帳戶權限移除後重跑）")
    return {"client_id": client["client_id"], "client_secret": client["client_secret"],
            "refresh_token": token["refresh_token"], "token_uri": client["token_uri"]}


def read_hidden(prompt):
    # The pasted address carries a one-time code. getpass only warns when echo stays
    # on and then reads anyway, so turn that warning into a stop before any input.
    # The prompt goes to the terminal, not to stdout: push out what was printed first,
    # or a piped stdout keeps the link in its buffer while this already waits.
    sys.stdout.flush()
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        try:
            return getpass.getpass(prompt)
        except getpass.GetPassWarning:
            raise SystemExit("這個終端機無法隱藏輸入，已中止。請改在一般的互動式終端機執行") from None


def write_credential(out, data):
    out = Path(out)
    # mkdir(parents=True) applies the mode to the last level only, so create each one.
    for folder in reversed([p for p in (out.parent, *out.parent.parents) if not p.exists()]):
        folder.mkdir(mode=0o700, exist_ok=True)
    tmp = out.with_name(out.name + ".tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(data, f)
        f.flush()
        os.fsync(f.fileno())
    os.chmod(tmp, 0o600)
    os.replace(tmp, out)


def main(argv=None):
    ap = argparse.ArgumentParser(description="kage Gmail 一次授權（唯讀）")
    ap.add_argument("--client", required=True, help="下載的桌面應用程式 OAuth 用戶端 JSON")
    ap.add_argument("--out", default=str(default_out()),
                    help="寫到哪（預設 $KAGE_V3_DATA_DIR/gmail-oauth.json，未設則 ~/kage-data/gmail-oauth.json）")
    a = ap.parse_args(argv)
    if os.environ.get("SSLKEYLOGFILE"):
        # Refused, not only ignored: a TLS library may read this variable by itself.
        raise SystemExit("環境設了 SSLKEYLOGFILE（TLS 金鑰記錄），授權碼與權杖可能因此外洩，已中止。"
                         "請先執行 unset SSLKEYLOGFILE 再重跑")
    client = load_client(a.client)
    verifier, state = new_verifier(), new_state()
    print("1. 打開這個連結、登入、按允許：\n")
    print(build_auth_url(client, state, challenge_for(verifier)))
    print("\n2. 瀏覽器會跳到 127.0.0.1 的錯誤頁，這是正常的。把那頁的完整網址貼在這裡，"
          "再按 Enter（畫面不會顯示你貼的內容）：")
    code = parse_redirect(read_hidden("> "), state)
    write_credential(a.out, credential_from(client, exchange(client, code, verifier)))
    print(f"\n完成：已寫入 {a.out}（權限 600）。kage 部署含讀信功能後才會用到。")


if __name__ == "__main__":
    main(sys.argv[1:])
