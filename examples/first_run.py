"""Guided, fixed-reply preview on a dedicated Linux account. Python stdlib only."""
import argparse
import getpass
import http.client
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import ssl
import stat
import subprocess
import sys
import tempfile
import warnings

ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "examples"
BIN = ROOT / "target/debug/kage"
HELP = "See docs/START.md or docs/START.zh-TW.md."
CMD = "python3 -I examples/first_run.py "
MARKER = "- category: demo_marker\n  regex: 'DEMO_PRIVATE_MARKER'\n  severity: block\n"
LAUNCH = {"KAGE_DISPATCHER": "claude", "KAGE_CLASSIFIER": "none", "KAGE_REVIEWER": "none"}


class Stop(Exception):
    """A user-facing error without credentials or API response bodies."""


def require(ok, reason):
    if not ok:
        raise Stop(reason)


def validate(ids):
    chat, owner, topic = ids
    require(all(type(i) is int for i in ids) and -(2**52) < chat < 0
            and 0 < owner < 2**52 and 0 < topic < 2**31,
            "Use a personal account in a new, named forum topic.")
    return ids


def credential(value):
    require(re.fullmatch(r"[0-9]{1,16}:[A-Za-z0-9_-]{20,128}", value),
            "Invalid token format. Copy only the dedicated test token from BotFather.")
    return value


def render(ids):
    cfg = (EXAMPLES / "config.yaml").read_text(encoding="utf-8")
    for key, number in zip(("chat_id", "user_id", "thread_id"), validate(ids)):
        cfg, count = re.subn(rf"(?m)^( +{key}: )-?[0-9]+\b", rf"\g<1>{number}", cfg)
        require(count == 1, "Unexpected examples/config.yaml. Use a clean checkout.")
    return cfg + '\nvoice: { stt: "off", tts: "off" }\n'


def fresh(folder):
    require(folder.is_absolute() and not folder.resolve().is_relative_to(ROOT)
            and not os.path.lexists(folder), "Choose a fresh account. Demo data must be "
            "outside this checkout and cannot already exist. For an existing demo use start.")


def settings(folder, token):
    fixture = str(folder / "demo-reply")
    require(not any(x in fixture for x in "\r\n"), "Use a one-line demo directory path.")
    values = dict(LAUNCH, CLAUDE_BIN=fixture, TELEGRAM_BOT_TOKEN=credential(token) if token is not None else "")
    return "".join(f"{key}={value}\n" for key, value in values.items())


def create(folder, ids, token):
    fresh(folder)
    files = {
        "config.yaml": render(ids),
        "reviewer/pii_patterns.yaml": MARKER,
        "ids.json": json.dumps(ids),
        "agents/supervisor/TLDR.md": "# Supervisor\nReturn a fixed test reply.\n",
        "agents/supervisor/permissions.yaml": "{}\n",
        "agents/supervisor/boundary.yaml": "allowed_roles: [owner]\ncannot_share_with: []\n",
        "demo-reply": (EXAMPLES / "demo-reply.sh").read_text(encoding="utf-8"),
        ".env": settings(folder, token),
    }
    for name in ("SUMMARY", "CONTEXT", "FULL"):
        files[f"agents/supervisor/{name}.md"] = f"# {name}\n"
    folder.mkdir(mode=0o700)
    try:
        for name in ("audit", "reviewer", "permissions", "skills", "cron", "kokoro",
                     "agents", "agents/supervisor", "agents/supervisor/memory", "agents/supervisor/skills", "agents/supervisor/evals"):
            (folder / name).mkdir(parents=True, mode=0o700)
        for name, text in files.items():
            path = folder / name
            with path.open("x", encoding="utf-8") as out:
                os.fchmod(out.fileno(), 0o700 if name == "demo-reply" else 0o600)
                out.write(text)
    except BaseException:
        # Only this call's exclusive, newly created directory can be incomplete.
        shutil.rmtree(folder)
        raise


def verify(folder):
    require(not folder.resolve().is_relative_to(ROOT) and folder.is_dir(),
            "Missing external demo folder. Run setup first.")
    for item in ("", ".env", "config.yaml", "ids.json", "demo-reply", "reviewer",
                 "reviewer/pii_patterns.yaml", "agents", "agents/supervisor"):
        path = folder / item
        info = path.lstat()
        require(not stat.S_ISLNK(info.st_mode) and info.st_uid == os.getuid()
                and not info.st_mode & 0o077,
                f"Use private files owned by your account. Check {item or 'the data folder'}.")
    require((folder / "demo-reply").read_bytes() == (EXAMPLES / "demo-reply.sh").read_bytes()
            and os.access(folder / "demo-reply", os.X_OK), "The reply fixture changed or cannot run.")
    ids = tuple(json.loads((folder / "ids.json").read_text()))
    require((folder / "config.yaml").read_text() == render(ids)
            and (folder / "reviewer/pii_patterns.yaml").read_text() == MARKER
            and not any((folder / name).exists() for name in ("model_overrides.json", "classifier_choice.json")),
            "The demo configuration changed. Use a fresh demo account.")
    env = (folder / ".env").read_text(encoding="utf-8")
    key = "TELEGRAM_BOT_TOKEN="
    token = env.rpartition(key)[-1].removesuffix("\n")
    require(env == settings(folder, token), "Check the .env format.")
    return token, ids


def private_tls():
    # The default context verifies certificates and host names, but it also honors
    # SSLKEYLOGFILE. Session keys on disk would let captured traffic reveal the token.
    context = ssl.create_default_context()
    context.keylog_filename = None
    return context


def request(token, method):
    # No redirects, proxies, offset changes, outgoing messages or logged URLs.
    conn = http.client.HTTPSConnection("api.telegram.org", timeout=15, context=private_tls())
    try:
        conn.request("POST", f"/bot{credential(token)}/{method}", body=b"")
        response = conn.getresponse()
        advice = {401: "Check the test token.", 404: "Check the test token.",
                  409: "Stop the other poller or use a new bot.", 429: "Wait before retrying."}
        require(response.status == 200, f"Telegram {response.status}. "
                + advice.get(response.status, "Check network access and retry."))
        body = json.loads(response.read(4 * 1024 * 1024))
        require(body.get("ok") is True, "Telegram rejected the request.")
        return body["result"]
    except (OSError, ValueError, KeyError, http.client.HTTPException):
        raise Stop("Telegram unavailable. Check time, network and CA certificates.") from None
    finally:
        conn.close()


def matching_ids(updates, command):
    matches = []
    for update in updates:
        msg = update.get("message") or {}
        chat, sender = msg.get("chat") or {}, msg.get("from") or {}
        if (msg.get("text") == command and msg.get("is_topic_message") is True
                and chat.get("type") == "supergroup" and chat.get("is_forum") is True
                and "username" not in chat and sender.get("is_bot") is False
                and not any(k in msg for k in ("sender_chat", "forward_origin", "via_bot"))):
            matches.append(validate((chat.get("id"), sender.get("id"), msg.get("message_thread_id"))))
    return matches


def match(updates, command):
    matches = matching_ids(updates, command)
    require(len(matches) == 1, "Expected one matching message. Use a new private forum topic, "
            "send the exact command once as yourself and retry setup with a fresh code.")
    return matches[0]


def delivery_probe(token, ids):
    """Look for the offline marker without acknowledging it or copying private updates."""
    try:
        bot = request(token, "getMe")
        name = bot.get("username", "")
        require(bot.get("is_bot") is True and re.fullmatch("[A-Za-z0-9_]+", name), "Check the test bot.")
        prefix = f"/hello@{name}"
        print(f"In the paired topic send {prefix} A while running. Wait for the reply.")
        print(f"Stop with Ctrl+C. Once stopped, send {prefix} B, then run start again.")
        updates = request(token, "getUpdates")
        require(isinstance(updates, list), "Invalid update batch.")
        queued = matching_ids(updates, prefix + " B").count(ids)
    except (Stop, AttributeError, TypeError, ValueError, OSError):
        # A failed diagnostic must neither suppress startup nor disclose the request URL.
        print("Queued B in first batch = unknown. Continuing startup.", flush=True)
        return
    print(f"Queued B in first batch = {queued}. Check the actual reply after restart.", flush=True)


def mask_id(value):
    """Shorten an identifier for terminal output: only the last four digits show."""
    if value is None or value == "":
        return str(value)
    digits = str(value).lstrip("-")
    # Four digits or fewer show none: the last four of a short identifier are the whole identifier.
    return "\u2026" + (digits[-4:] if len(digits) > 4 else "")


def discover(token):
    bot = request(token, "getMe")
    name = bot.get("username", "")
    require(bot.get("is_bot") and re.fullmatch("[A-Za-z0-9_]+", name), "Check the test bot.")
    require(request(token, "getWebhookInfo").get("url") == "",
            "Webhook active. Use a new bot. Nothing was removed.")
    command = f"/link@{name} {secrets.token_hex(12)}"
    print("In your PRIVATE test group, send this once in a NEW topic as yourself:")
    print(command)
    input("After sending, press Enter here. Do not forward the message. ")
    ids = match(request(token, "getUpdates"), command)
    print(f"Bot @{name}    Group {mask_id(ids[0])}    Owner {mask_id(ids[1])}    Topic {ids[2]}")
    require(input("Only if you sent that command in the intended topic, type YES: ") == "YES",
            "Cancelled. No files saved.")
    return ids


NETWORK = (
    "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY",
    "http_proxy", "https_proxy", "no_proxy", "all_proxy",
    "CARGO_HTTP_PROXY", "CARGO_HTTP_CAINFO", "CARGO_HTTP_PROXY_CAINFO",
    "SSL_CERT_FILE", "CURL_CA_BUNDLE",
)


def build_env():
    return {k: os.environ[k] for k in ("HOME", "PATH", "CARGO_HOME", "RUSTUP_HOME", "LANG",
                                      "TERM", "RUSTUP_TOOLCHAIN") if k in os.environ}


def fetch_env():
    env = build_env()
    env.update({k: os.environ[k] for k in NETWORK if os.environ.get(k)})
    for name in ("SSL_CERT_FILE", "CURL_CA_BUNDLE"):
        if name in env:
            env.setdefault("CARGO_HTTP_CAINFO", env[name])
    return env


def tools():
    require(platform.system() == "Linux" and platform.machine() == "x86_64",
            "The reference preview targets x86-64 Linux.")
    needed = ("cargo", "rustc", "cc", "c++", "make", "perl", "pkg-config", "ar", "git")
    missing = [tool for tool in needed if not shutil.which(tool)]
    if missing:
        hint = " See docs/START.md for package and toolchain setup."
        if "cargo" in missing or "rustc" in missing:
            hint += (' If rustup is already installed, reopen your terminal or run '
                     '. "$HOME/.cargo/env" in your shell if that file exists.')
        raise Stop("Missing tools: " + ", ".join(missing) + "." + hint)
    for command, fix in [(["cargo", "--version"], "Run rustup toolchain install 1.96.0 --profile minimal."),
                         (["rustc", "--version"], "Install Rust 1.96.0 via rustup."),
                         (["pkg-config", "--exists", "openssl"], "Install libssl-dev."),
                         (["perl", "-MFindBin", "-MFile::Spec", "-e", "1"], "Install full Perl.")]:
        result = subprocess.run(command, capture_output=True, timeout=15, env=build_env())
        require(result.returncode == 0, fix)
        if command[0] == "rustc":
            print(result.stdout.decode().strip(), "(reference: 1.96.0)")
    print("Build tools found. The demo will verify compilation.")


def isolation_error(stderr):
    # Never forward raw diagnostics, response bodies, account names or paths.
    data = stderr.lower()
    for pattern, detail in (
        (b"netlink_route", "NETLINK_ROUTE socket denied while setting up loopback."),
        (b"rtm_newaddr", "Network loopback setup failed (RTM_NEWADDR)."),
        (b"loopback", "Network loopback setup failed."),
        (b"mount proc", "Mounting /proc failed."),
        (b"/proc", "Access to /proc failed."),
        (b"namespace", "User namespace creation failed."),
    ):
        if pattern in data:
            break
    else:
        detail = "Check the merged /usr layout and executable mounts."
    return ("Bubblewrap isolation failed. " + detail +
            " Keep system protections enabled. See Troubleshooting in docs/START.md."
            " For pairing, retry as a regular user in a fresh Debian 13 VM. The local demo can run separately.")


def probe(fixture):
    require(Path("/usr/bin/bwrap").is_file(), "Install bubblewrap for Telegram. Local demo still works.")
    result = subprocess.run([str(fixture), "--print"], input=b"fixture check\n",
                            capture_output=True, timeout=12,
                            env={"PATH": "/usr/bin:/bin", "TELEGRAM_BOT_TOKEN": "dummy"})
    if result.returncode:
        raise Stop(isolation_error(result.stderr))
    a, b = map(json.loads, result.stdout.splitlines())
    require(a["message"]["content"][0]["text"] == b["result"] == "Demo received"
            and b["is_error"] is False, "Unexpected fixture output. Use a fresh checkout.")
    print("Isolated reply OK. No model or Telegram connection used.")


def check_fixture():
    with tempfile.TemporaryDirectory(dir=Path.home()) as name:
        folder = Path(name) / "sample"
        create(folder, (-1007000, 801, 23), None)
        probe(folder / "demo-reply")


def cargo(command, env):
    with subprocess.Popen(command, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        elapsed = 0
        while True:
            try:
                out, err = child.communicate(timeout=20)
                return child.returncode, out, err
            except subprocess.TimeoutExpired:
                elapsed += 20
                print(f"[{elapsed}s] Cargo is still working. Ctrl+C stops it. Rerun to resume.", flush=True)


def cached_dependencies(target):
    # Estimate reusable space only for a low-space retry. Count allocated
    # library blocks once, without following links or crossing filesystems.
    deps = target / "debug" / "deps"
    if not deps.is_dir() or deps.is_symlink() or deps.parent.is_symlink():
        return 0
    device = target.stat().st_dev
    blocks = {}
    for lib in deps.glob("lib*.rlib"):
        try:
            info = lib.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode) and info.st_dev == device:
            blocks[info.st_ino] = info.st_blocks
    return sum(blocks.values()) * 512


def demo(use_fixture):
    print("Local preview. No bot will start. The first build can take several minutes.", flush=True)
    target = ROOT / "target"
    free = shutil.disk_usage(target if target.is_dir() else ROOT).free
    minimum = 1536 * 1024**2
    if free < minimum and not (target / "debug/kage").is_file():
        require(free + cached_dependencies(target) >= minimum,
                "Less than 1.5 GiB available including cached libraries. Move the project to a larger "
                "volume or free space and retry. Plan for 3 GiB including dependencies.")
    if free < 3 * 1024**3:
        print("Less than 3 GiB free. Check the project and Cargo cache volumes with df -h.")
    # Cargo fetch does not run project build scripts. Keep proxy credentials out
    # of the build, test harness, reply fixture and subsequent pairing.
    if os.environ.get("CARGO_NET_OFFLINE", "").lower() not in ("true", "1"):
        fetch = ["cargo", "fetch", "--locked", "--target", "x86_64-unknown-linux-gnu"]
        print("Fetching locked dependencies if needed.", flush=True)
        status, _, err = cargo(fetch, fetch_env())
        if status:
            detail = "Registry download failed."
            for pattern, reason in ((b"resolve host", "DNS lookup failed."),
                                    (b"certificate", "TLS certificate error."),
                                    (b"tls", "TLS error."), (b"timed out", "Download timed out.")):
                if pattern in err.lower():
                    detail = reason
                    break
            raise Stop(f"{detail} Check proxy, CA and network settings. Retry privately with "
                       + " ".join(fetch) + " then rerun demo. Do not share raw logs.")
    env = build_env()
    env.update(CARGO_TARGET_DIR=str(target), CARGO_PROFILE_DEV_DEBUG="0",
               CARGO_BUILD_JOBS="2", KAGE_DEMO_FIXTURE=str(int(use_fixture)), CARGO_NET_OFFLINE="true")
    print("Compiling and testing with Cargo offline.", flush=True)
    status, out, err = cargo(["cargo", "test", "--locked", "--offline", "--quiet",
                              "--message-format=short", "--test", "first_run", "--", "--nocapture"], env)
    if status:
        sys.stderr.buffer.write(err)
        sys.stderr.buffer.flush()
    sys.stdout.buffer.write(out)
    sys.stdout.buffer.flush()
    require(status == 0 and b"Hello -> supervisor -> Demo received" in out,
            "Local test failed. Check the build output. For missing crates, fetch online first.")
    print("Local demo passed. No real messages sent.")


def start(folder):
    import fcntl
    token, ids = verify(folder)
    probe(folder / "demo-reply")
    require(BIN.is_file() and os.access(BIN, os.X_OK), "Run demo first to rebuild the preview.")
    # Hold the advisory lock across exec. Other, independently launched consumers
    # cannot be detected by a file lock, so a dedicated test bot is still required.
    lock = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        os.set_inheritable(lock, True)
        delivery_probe(token, ids)
        os.chdir(folder)
        os.execve(BIN, [str(BIN)], dict(LAUNCH, HOME=str(Path.home()), PATH="/usr/bin:/bin",
                                       KAGE_V3_DATA_DIR=str(folder), CLAUDE_BIN=str(folder / "demo-reply")))
    except BlockingIOError:
        raise Stop("Demo already running. Stop the first terminal before retrying.") from None
    finally:
        os.close(lock)


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=HELP)
    parser.add_argument("step", choices=("isolation", "check", "demo", "setup", "start"), nargs="?", default="check",
                        help="probe isolation alone, check tools, demo locally, set up a new Telegram test bot, or start it")
    step = parser.parse_args().step
    require(sys.version_info >= (3, 10), "Use Python 3.10 or newer.")
    os.umask(0o077)
    folder = Path.home().resolve() / "kage-demo-data"
    require(platform.system() == "Linux", "Use the Linux preview environment.")
    if step == "isolation":
        require(platform.machine() == "x86_64", "The reference preview targets x86-64 Linux.")
        require(os.geteuid() != 0, "Run isolation without sudo as the regular user who will pair the test bot.")
        check_fixture()
        return
    if step in ("setup", "start"):
        require(os.geteuid() != 0, "Use a dedicated, unprivileged account for Telegram.")
        require(not any(os.environ.get(k) for k in ("KAGE_V3_DATA_DIR", "TELEGRAM_BOT_TOKEN")),
                "Use a fresh shell on a dedicated test account without bot variables.")
    if step == "start":
        return start(folder)
    if step == "setup":
        # Refused, not only ignored: a TLS library may read this variable by itself.
        require(not os.environ.get("SSLKEYLOGFILE"), "TLS key logging is on, which could expose the bot token. "
                "Run unset SSLKEYLOGFILE and retry.")
    tools()
    if step == "demo":
        demo(False)
        return
    if step == "setup":
        fresh(folder)
        require(sys.stdin.isatty() and sys.stderr.isatty(), "Use a private interactive terminal.")
    check_fixture()
    if step == "check":
        print("Local test: " + CMD + "demo")
        print("Optional Telegram pairing: " + CMD + "setup")
        return
    demo(True)
    require(BIN.is_file() and os.access(BIN, os.X_OK), "Build the debug binary with cargo build --locked --bin kage.")
    print("Only paste a disposable test token here. On confirmation, ~/kage-demo-data/.env stores it in plain text (0600).")
    print("Use a new bot with no webhook or other poller. Only api.telegram.org is queried for pairing.")
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        token = credential(getpass.getpass("Dedicated test bot token (hidden): ").strip())
    ids = discover(token)
    create(folder, ids, token)
    print("Saved private demo data in ~/kage-demo-data. No daemon started.")
    print("Next: " + CMD + "start")


if __name__ == "__main__":
    try:
        main()
    except Stop as exc:
        sys.exit(f"Stopped. {exc} {HELP}")
    except (EOFError, KeyboardInterrupt, getpass.GetPassWarning):
        sys.exit("Stopped. Use a private terminal with hidden input.")
    except (OSError, ValueError, TypeError, KeyError, subprocess.TimeoutExpired):
        sys.exit("Stopped. Check directory permissions, demo files and system tools. " + HELP)
