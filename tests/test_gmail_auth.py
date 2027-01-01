"""scripts/gmail_auth.py: one-time Gmail consent → <data_dir>/gmail-oauth.json."""
import importlib.util
import io
import json
import os
import ssl
import stat
import warnings
from pathlib import Path
from urllib.parse import parse_qs, urlparse

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/gmail_auth.py"
spec = importlib.util.spec_from_file_location("gmail_auth", SCRIPT)
ga = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ga)

CLIENT = {"installed": {"client_id": "cid.apps.googleusercontent.com", "client_secret": "sec",
                        "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                        "token_uri": "https://oauth2.googleapis.com/token"}}


@pytest.fixture(autouse=True)
def no_inherited_tls_key_log(monkeypatch):
    # main() stops when this variable is set, so one left in the developer's shell
    # must not decide the result; the tests that need it set it themselves.
    monkeypatch.delenv("SSLKEYLOGFILE", raising=False)


def write_client(tmp_path, data=CLIENT):
    p = tmp_path / "client.json"
    p.write_text(json.dumps(data))
    return p


def test_load_client_accepts_desktop_client(tmp_path):
    c = ga.load_client(write_client(tmp_path))
    assert c["client_id"] == "cid.apps.googleusercontent.com"
    assert c["token_uri"] == "https://oauth2.googleapis.com/token"


def test_load_client_rejects_web_client(tmp_path):
    with pytest.raises(SystemExit, match="桌面"):
        ga.load_client(write_client(tmp_path, {"web": CLIENT["installed"]}))


def test_auth_url_is_read_only_offline_consent_pkce():
    url = ga.build_auth_url(CLIENT["installed"], state="st", challenge="ch")
    q = parse_qs(urlparse(url).query)
    assert q["scope"] == ["https://www.googleapis.com/auth/gmail.readonly"]
    assert q["access_type"] == ["offline"]
    assert q["prompt"] == ["consent"]
    assert q["code_challenge_method"] == ["S256"]
    assert q["code_challenge"] == ["ch"]
    assert q["state"] == ["st"]
    assert q["redirect_uri"] == [ga.REDIRECT_URI]
    assert q["response_type"] == ["code"]


def test_pkce_challenge_is_s256_of_verifier():
    # RFC 7636 appendix B
    assert ga.challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk") == \
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"


def test_parse_redirect_takes_code_and_checks_state():
    pasted = f"{ga.REDIRECT_URI}/?state=st&code=4/0Abc&scope=x"
    assert ga.parse_redirect(pasted, "st") == "4/0Abc"
    with pytest.raises(SystemExit, match="state"):
        ga.parse_redirect(pasted, "other")


def test_parse_redirect_reports_denied():
    with pytest.raises(SystemExit, match="access_denied"):
        ga.parse_redirect(f"{ga.REDIRECT_URI}/?error=access_denied&state=st", "st")


def test_parse_redirect_accepts_bare_code():
    assert ga.parse_redirect("  4/0Abc  ", "st") == "4/0Abc"


def test_credential_from_token_needs_refresh_token():
    with pytest.raises(SystemExit, match="refresh_token"):
        ga.credential_from(CLIENT["installed"], {"access_token": "a"})
    c = ga.credential_from(CLIENT["installed"], {"access_token": "a", "refresh_token": "r"})
    assert c == {"client_id": "cid.apps.googleusercontent.com", "client_secret": "sec",
                 "refresh_token": "r", "token_uri": "https://oauth2.googleapis.com/token"}


def test_write_credential_is_owner_only_and_atomic(tmp_path):
    out = tmp_path / "gmail-oauth.json"
    ga.write_credential(out, {"refresh_token": "r"})
    assert json.loads(out.read_text()) == {"refresh_token": "r"}
    assert stat.S_IMODE(out.stat().st_mode) == 0o600
    assert not list(tmp_path.glob("*.tmp"))


def test_main_flow_wires_exchange_and_write(tmp_path, monkeypatch):
    out = tmp_path / "gmail-oauth.json"
    seen = {}

    def fake_exchange(client, code, verifier):
        seen["code"], seen["verifier"] = code, verifier
        return {"access_token": "a", "refresh_token": "r"}

    monkeypatch.setattr(ga, "exchange", fake_exchange)
    monkeypatch.setattr(ga, "new_state", lambda: "st")
    monkeypatch.setattr("builtins.input", lambda _p="": pytest.fail("the pasted address must not echo"))
    monkeypatch.setattr("getpass.getpass", lambda _p="": f"{ga.REDIRECT_URI}/?state=st&code=C1")
    ga.main(["--client", str(write_client(tmp_path)), "--out", str(out)])
    assert seen["code"] == "C1" and seen["verifier"]
    assert json.loads(out.read_text())["refresh_token"] == "r"
    assert stat.S_IMODE(out.stat().st_mode) == 0o600


def test_exchange_never_logs_tls_session_keys(tmp_path, monkeypatch):
    keylog = str(tmp_path / "tls-keys")
    monkeypatch.setenv("SSLKEYLOGFILE", keylog)
    # The variable is live here: a plain default context would record keys.
    assert ssl.create_default_context().keylog_filename == keylog
    calls = []

    def fake_urlopen(req, **kwargs):
        calls.append((req, kwargs))
        return io.BytesIO(b'{"refresh_token": "r"}')

    monkeypatch.setattr(ga.urllib.request, "urlopen", fake_urlopen)
    client = ga.load_client(write_client(tmp_path))
    assert ga.exchange(client, "C1", "V1") == {"refresh_token": "r"}
    [(req, kwargs)] = calls
    assert req.full_url == client["token_uri"]
    context = kwargs.get("context")
    assert isinstance(context, ssl.SSLContext)
    assert context.keylog_filename is None
    assert context.check_hostname is True
    assert context.verify_mode == ssl.CERT_REQUIRED


def test_main_refuses_tls_key_logging_before_the_link_and_any_input(tmp_path, monkeypatch, capsys):
    out = tmp_path / "gmail-oauth.json"
    asked = []
    monkeypatch.setenv("SSLKEYLOGFILE", str(tmp_path / "tls-keys"))
    monkeypatch.setattr("getpass.getpass", lambda _p="": asked.append(True) or "C1")
    monkeypatch.setattr(ga, "exchange", lambda *_a: {"refresh_token": "r"})
    with pytest.raises(SystemExit, match="unset SSLKEYLOGFILE"):
        ga.main(["--client", str(write_client(tmp_path)), "--out", str(out)])
    assert capsys.readouterr().out == ""
    assert not asked and not out.exists()


def test_main_stops_without_reading_when_echo_cannot_be_disabled(tmp_path, monkeypatch):
    out = tmp_path / "gmail-oauth.json"
    read = []

    def echoing_getpass(_p=""):
        # What getpass does on a terminal it cannot control: warn, then read with echo.
        warnings.warn("Can not control echo on the terminal.", ga.getpass.GetPassWarning)
        read.append(True)
        return f"{ga.REDIRECT_URI}/?state=st&code=C1"

    monkeypatch.setattr("getpass.getpass", echoing_getpass)
    monkeypatch.setattr(ga, "new_state", lambda: "st")
    monkeypatch.setattr(ga, "exchange", lambda *_a: pytest.fail("no exchange after an aborted prompt"))
    with pytest.raises(SystemExit, match="隱藏"):
        ga.main(["--client", str(write_client(tmp_path)), "--out", str(out)])
    assert not read and not out.exists()


def test_prompt_says_the_input_stays_hidden(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr("getpass.getpass", lambda _p="": "C1")
    monkeypatch.setattr(ga, "exchange", lambda *_a: {"refresh_token": "r"})
    ga.main(["--client", str(write_client(tmp_path)), "--out", str(tmp_path / "o.json")])
    assert "不會顯示" in capsys.readouterr().out


def test_link_is_flushed_before_the_hidden_prompt_reads(tmp_path, monkeypatch):
    # getpass reads from the terminal, not from stdout: with stdout piped the link
    # would sit in the buffer while the prompt already waits for the pasted address.
    class Piped(io.StringIO):
        flushed = ""

        def flush(self):
            Piped.flushed = self.getvalue()
            super().flush()

    out = Piped()
    seen = []
    monkeypatch.setattr(ga.sys, "stdout", out)
    monkeypatch.setattr("getpass.getpass", lambda _p="": seen.append(Piped.flushed) or "C1")
    monkeypatch.setattr(ga, "exchange", lambda *_a: {"refresh_token": "r"})
    ga.main(["--client", str(write_client(tmp_path)), "--out", str(tmp_path / "o.json")])
    assert len(seen) == 1
    assert "accounts.google.com" in seen[0] and "不會顯示" in seen[0]


def test_write_credential_creates_a_private_folder_and_keeps_existing_ones(tmp_path):
    old = os.umask(0o022)
    try:
        ga.write_credential(tmp_path / "new" / "c.json", {})
        shared = tmp_path / "shared"
        shared.mkdir(mode=0o755)
        ga.write_credential(shared / "c.json", {})
    finally:
        os.umask(old)
    assert stat.S_IMODE((tmp_path / "new").stat().st_mode) == 0o700
    assert stat.S_IMODE(shared.stat().st_mode) == 0o755


def test_write_credential_makes_every_new_folder_level_private(tmp_path):
    shared = tmp_path / "shared"
    old = os.umask(0o022)
    try:
        shared.mkdir(mode=0o755)
        ga.write_credential(shared / "a" / "b" / "c.json", {})
    finally:
        os.umask(old)
    modes = [stat.S_IMODE(p.stat().st_mode) for p in (shared, shared / "a", shared / "a" / "b")]
    assert modes == [0o755, 0o700, 0o700]


@pytest.mark.parametrize("value, folder", [("custom", "custom"), ("", "home/kage-data"), (None, "home/kage-data")])
def test_default_output_follows_the_data_folder(tmp_path, monkeypatch, value, folder):
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    if value is None:
        monkeypatch.delenv("KAGE_V3_DATA_DIR", raising=False)
    else:
        monkeypatch.setenv("KAGE_V3_DATA_DIR", value and str(tmp_path / value))
    monkeypatch.setattr("getpass.getpass", lambda _p="": "C1")
    monkeypatch.setattr(ga, "exchange", lambda *_a: {"refresh_token": "r"})
    # Capture the path instead of writing: a wrong default must not touch a real credential.
    written = []
    monkeypatch.setattr(ga, "write_credential", lambda path, _data: written.append(Path(path)))
    ga.main(["--client", str(write_client(tmp_path))])
    assert written == [tmp_path / folder / "gmail-oauth.json"]
