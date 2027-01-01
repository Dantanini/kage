"""Fresh-install regressions. Fake Telegram calls and never start a service."""
import contextlib
import copy
import io
import json
import os
import re
from pathlib import Path
import ssl
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
import first_run as wizard
sys.path.pop(0)

IDS = (-1007000, 801, 23)
SECRET = "42:" + "d" * 35
PAIR = "/link@ExampleBot abc"
MESSAGE = {"text": PAIR, "is_topic_message": True, "message_thread_id": 23,
           "chat": {"type": "supergroup", "is_forum": True, "id": -1007000},
           "from": {"is_bot": False, "id": 801}}


class FirstRun(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.data = Path(temp.name) / "test data"

    def test_fixed_config_and_private_files(self):
        wizard.create(self.data, IDS, SECRET)
        cfg = yaml.safe_load((self.data / "config.yaml").read_text())
        self.assertEqual(cfg["roles"]["owner"]["user_id"], IDS[1])
        self.assertEqual(cfg["roles"]["owner"]["chat_id"], IDS[0])
        self.assertEqual(cfg["agents"][0]["thread_id"], IDS[2])
        self.assertEqual(cfg["agents"][0]["boundary"]["allowed_roles"], ["owner"])
        self.assertEqual(cfg["voice"], {"stt": "off", "tts": "off"})
        self.assertTrue((self.data / "agents/supervisor/TLDR.md").is_file())
        self.assertEqual(self.data.stat().st_mode & 0o777, 0o700)
        self.assertEqual((self.data / ".env").stat().st_mode & 0o777, 0o600)
        self.assertIn(SECRET, (self.data / ".env").read_text())
        for path in self.data.rglob("*"):
            if path.is_file() and path.name != ".env":
                self.assertNotIn(SECRET, path.read_text())

    def test_no_overwrites_or_symlink_targets(self):
        wizard.create(self.data, IDS, SECRET)
        before = (self.data / ".env").read_bytes()
        link = self.data.parent / "link"
        link.symlink_to(self.data)
        for dest in [self.data, link, wizard.ROOT / "unsafe-data"]:
            with self.assertRaises(wizard.Stop):
                wizard.create(dest, IDS, SECRET)
        self.assertEqual((self.data / ".env").read_bytes(), before)

    def test_reject_bad_values_before_writes(self):
        for ids in [(1, 4, 9), (-1, 0, 9), (-1, 4, 0), (-1, 4, 2**31), (-1, True, 9)]:
            with self.assertRaises(wizard.Stop):
                wizard.create(self.data, ids, SECRET)
        for token in ["", "bad", SECRET + "\nOTHER=1", "https://example.invalid"]:
            with self.assertRaises(wizard.Stop):
                wizard.create(self.data, IDS, token)
        self.assertFalse(self.data.exists())

    def test_confirm_only_unique_personal_topic_command(self):
        self.assertEqual(wizard.match([{"message": MESSAGE}], PAIR), IDS)
        self.assertRaises(wizard.Stop, wizard.match, [{"message": MESSAGE}] * 2, PAIR)
        for change in [{"text": PAIR + "1"}, {"sender_chat": {}}, {"forward_origin": {}},
                       {"chat": {"type": "private"}}, {"from": {"is_bot": True, "id": 2}},
                       {"is_topic_message": False}, {"message_thread_id": None}]:
            item = copy.deepcopy(MESSAGE)
            item.update(change)
            with self.assertRaises(wizard.Stop):
                wizard.match([{"message": item}], PAIR)

    def test_explicit_pairing_and_confirmation(self):
        with patch.object(wizard, "request", side_effect=[
                {"username": "ExampleBot", "is_bot": True}, {"url": ""}, [{"message": MESSAGE}]
             ]) as api, patch.object(wizard.secrets, "token_hex", return_value="abc"), \
             patch("builtins.input", side_effect=["", "YES"]), contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(wizard.discover(SECRET), IDS)
        self.assertNotIn(SECRET, out.getvalue())
        self.assertEqual([call.args[1] for call in api.call_args_list],
                         ["getMe", "getWebhookInfo", "getUpdates"])

    def test_mask_id_keeps_only_the_tail(self):
        self.assertEqual(wizard.mask_id(5550004321), "\u20264321")
        self.assertEqual(wizard.mask_id(-1009990001234), "\u20261234")
        self.assertEqual(wizard.mask_id(12345), "\u20262345")
        for short in (1234, -1234, 7):
            self.assertEqual(wizard.mask_id(short), "\u2026")
        self.assertEqual(wizard.mask_id(None), "None")
        self.assertEqual(wizard.mask_id(""), "")

    def test_pairing_output_masks_group_and_owner(self):
        chat, owner = -1009990001234, 5550004321
        message = dict(MESSAGE, chat=dict(MESSAGE["chat"], id=chat), **{"from": {"is_bot": False, "id": owner}})
        with patch.object(wizard, "request", side_effect=[
                {"username": "ExampleBot", "is_bot": True}, {"url": ""}, [{"message": message}]
             ]), patch.object(wizard.secrets, "token_hex", return_value="abc"), \
             patch("builtins.input", side_effect=["", "YES"]), \
             contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(wizard.discover(SECRET), (chat, owner, 23))
        text = out.getvalue()
        for full in (chat, owner):
            self.assertNotIn(str(abs(full)), text)
        self.assertIn("Group \u20261234    Owner \u20264321    Topic 23", text)

    def test_cancel_or_existing_webhook(self):
        identity = {"username": "ExampleBot", "is_bot": True}
        for url in ["https://example.invalid", ""]:
            with patch.object(wizard, "request", side_effect=[
                 identity, {"url": url}, [{"message": MESSAGE}]
                 ]) as api, patch.object(wizard.secrets, "token_hex", return_value="abc"), \
                 patch("builtins.input", side_effect=["", "no"]):
                with self.assertRaises(wizard.Stop):
                    wizard.discover(SECRET)
                if url:
                    self.assertEqual(api.call_count, 2)

    def test_error_hides_credentials(self):
        with patch.object(wizard.http.client, "HTTPSConnection") as conn:
            conn.return_value.request.side_effect = OSError(SECRET)
            with self.assertRaises(wizard.Stop) as exc:
                wizard.request(SECRET, "getMe")
            self.assertNotIn(SECRET, str(exc.exception))

    def assert_private_tls(self, context):
        self.assertIsInstance(context, ssl.SSLContext)
        self.assertIsNone(context.keylog_filename)
        self.assertTrue(context.check_hostname)
        self.assertEqual(context.verify_mode, ssl.CERT_REQUIRED)

    def test_request_never_logs_tls_session_keys(self):
        keylog = str(self.data.parent / "tls-keys")
        with patch.dict(os.environ, {"SSLKEYLOGFILE": keylog}), \
             patch.object(wizard.http.client, "HTTPSConnection") as conn:
            # The variable is live here: a plain default context would record keys.
            self.assertEqual(ssl.create_default_context().keylog_filename, keylog)
            response = conn.return_value.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"ok": true, "result": {}}'
            self.assertEqual(wizard.request(SECRET, "getMe"), {})
        self.assert_private_tls(conn.call_args.kwargs.get("context"))

    def test_every_pairing_call_uses_the_private_tls_context(self):
        replies = [{"username": "ExampleBot", "is_bot": True}, {"url": ""}, [{"message": MESSAGE}]]
        with patch.dict(os.environ, {"SSLKEYLOGFILE": str(self.data.parent / "tls-keys")}), \
             patch.object(wizard.http.client, "HTTPSConnection") as conn, \
             patch.object(wizard.secrets, "token_hex", return_value="abc"), \
             patch("builtins.input", side_effect=["", "YES"]), contextlib.redirect_stdout(io.StringIO()):
            response = conn.return_value.getresponse.return_value
            response.status = 200
            response.read.side_effect = [json.dumps({"ok": True, "result": r}).encode() for r in replies]
            self.assertEqual(wizard.discover(SECRET), IDS)
        self.assertEqual(conn.call_count, 3)
        for call in conn.call_args_list:
            self.assert_private_tls(call.kwargs.get("context"))

    def test_setup_refuses_tls_key_logging_before_asking_for_the_token(self):
        env = {"HOME": str(self.data.parent), "SSLKEYLOGFILE": str(self.data.parent / "tls-keys")}
        with contextlib.ExitStack() as stack:
            enter = stack.enter_context
            enter(patch.dict(os.environ, env, clear=True))
            enter(patch.object(sys, "argv", ["first_run.py", "setup"]))
            enter(patch.object(wizard.os, "umask"))
            enter(patch.object(wizard.os, "geteuid", return_value=1001))
            for stream in (sys.stdin, sys.stderr):
                enter(patch.object(stream, "isatty", return_value=True))
            tools = enter(patch.object(wizard, "tools"))
            for name in ("check_fixture", "demo", "discover", "create"):
                enter(patch.object(wizard, name))
            enter(patch.object(wizard, "BIN", Path(sys.executable)))
            enter(contextlib.redirect_stdout(io.StringIO()))
            ask = enter(patch.object(wizard.getpass, "getpass", return_value=SECRET))
            with self.assertRaisesRegex(wizard.Stop, "unset SSLKEYLOGFILE"):
                wizard.main()
            ask.assert_not_called()
            tools.assert_not_called()

    def test_changed_or_insecure_setup_cannot_launch(self):
        wizard.create(self.data, IDS, SECRET)
        wizard.verify(self.data)
        env = self.data / ".env"
        env.chmod(0o644)
        self.assertRaises(wizard.Stop, wizard.verify, self.data)
        env.chmod(0o600)
        config = self.data / "config.yaml"
        config.write_text(config.read_text().replace("supervisor", "other"))
        self.assertRaises(wizard.Stop, wizard.verify, self.data)

    def test_changed_fixture_not_executed(self):
        wizard.create(self.data, IDS, SECRET)
        (self.data / "demo-reply").write_text("unexpected")
        with patch.object(wizard.os, "execve") as launch:
            self.assertRaises(wizard.Stop, wizard.start, self.data)
            launch.assert_not_called()

    def test_fixture_selection_is_pinned_on_disk(self):
        wizard.create(self.data, IDS, SECRET)
        env = self.data / ".env"
        text = env.read_text()
        self.assertIn("CLAUDE_BIN=" + str(self.data / "demo-reply") + "\n", text)
        for key, value in wizard.LAUNCH.items():
            self.assertIn(f"{key}={value}\n", text)
        env.write_text(text.replace("KAGE_CLASSIFIER=none", "KAGE_CLASSIFIER=other"))
        self.assertRaises(wizard.Stop, wizard.verify, self.data)

    def test_restart_probe_is_scoped_read_only_and_does_not_echo(self):
        offline = dict(MESSAGE, text="/hello@ExampleBot B")
        others = [MESSAGE, dict(offline, message_thread_id=91), dict(offline, sender_chat={}),
                  dict(offline, text="/hello@ExampleBot A"), dict(offline, text="private phrase"),
                  dict(offline, **{"from": {"id": 77, "is_bot": False}})]
        identity = {"username": "ExampleBot", "is_bot": True}
        for batch, expected in [(others, 0), (others + [offline], 1)]:
            updates = [{"message": m} for m in batch]
            with patch.object(wizard, "request", side_effect=[identity, updates]) as api, \
                    contextlib.redirect_stdout(io.StringIO()) as out:
                wizard.delivery_probe(SECRET, IDS)
            self.assertEqual([c.args for c in api.call_args_list], [(SECRET, "getMe"), (SECRET, "getUpdates")])
            self.assertIn(f"Queued B in first batch = {expected}", out.getvalue())
            self.assertIn("/hello@ExampleBot B", out.getvalue())
            for hidden in [SECRET, PAIR, "private phrase", str(IDS[0])]:
                self.assertNotIn(hidden, out.getvalue())

    def test_restart_probe_failure_is_not_an_empty_queue(self):
        with patch.object(wizard, "request", side_effect=wizard.Stop(SECRET)), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            wizard.delivery_probe(SECRET, IDS)
        self.assertIn("unknown", out.getvalue())
        self.assertNotIn(SECRET, out.getvalue())
        self.assertNotIn("= 0", out.getvalue())

    def test_setup_and_start_boundary(self):
        home = self.data.parent
        folder = home / "kage-demo-data"
        with contextlib.ExitStack() as stack:
            old = os.umask(0o077)
            stack.callback(os.umask, old)
            stack.enter_context(patch.dict(os.environ, {"HOME": str(home), "UNRELATED": "other"}, clear=True))
            stack.enter_context(patch.object(wizard.os, "geteuid", return_value=1001))
            stack.enter_context(patch.object(wizard, "BIN", Path(sys.executable)))
            for handle in (sys.stdin, sys.stderr):
                stack.enter_context(patch.object(handle, "isatty", return_value=True))
            for fn in ("tools", "check_fixture", "probe"):
                stack.enter_context(patch.object(wizard, fn))
            demo = stack.enter_context(patch.object(wizard, "demo"))
            stack.enter_context(patch.object(wizard.getpass, "getpass", return_value=SECRET))
            stack.enter_context(patch.object(wizard, "request", side_effect=[
                {"username": "ExampleBot", "is_bot": True}, {"url": ""}, [{"message": MESSAGE}]
            ]))
            stack.enter_context(patch.object(wizard.secrets, "token_hex", return_value="abc"))
            stack.enter_context(patch("builtins.input", side_effect=["", "YES"]))
            stack.enter_context(patch.object(wizard.os, "chdir"))
            launch = stack.enter_context(patch.object(wizard.os, "execve"))
            out = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            with patch.object(sys, "argv", ["first_run.py", "setup"]):
                wizard.main()
            demo.assert_called_once_with(True)
            launch.assert_not_called()
            wizard.verify(folder)
            with patch.object(sys, "argv", ["first_run.py", "start"]), patch.object(wizard, "delivery_probe") as probe:
                wizard.main()
            probe.assert_called_once_with(SECRET, IDS)
            launch.assert_called_once()
            binary, args, env = launch.call_args.args
            self.assertEqual(args, [str(binary)])
            self.assertEqual(env["KAGE_V3_DATA_DIR"], str(folder))
            self.assertEqual(env["CLAUDE_BIN"], str(folder / "demo-reply"))
            self.assertNotIn("UNRELATED", env)
            self.assertNotIn(SECRET, str(env) + out.getvalue())


class PreviewSafety(unittest.TestCase):
    def test_version_and_distribution(self):
        root = wizard.ROOT
        manifest = (root / "Cargo.toml").read_text()
        version = re.search(r'name = "kage"\nversion = "([^"]+)"', manifest)[1]
        self.assertIn(f'name = "kage"\nversion = "{version}"', (root / "Cargo.lock").read_text())
        dist = root / "distribution" if (root / "distribution").is_dir() else root
        if dist == root:
            self.assertRegex(version, r"^\d+\.\d+\.\d+-rc[1-9]\d*$")
        for suffix in ("", ".zh-TW"):
            readme = (dist / f"README{suffix}.md").read_text()
            self.assertIn(f"v{version}" if dist == root else "v@VERSION@", readme)
            self.assertIn(f"(docs/START{suffix}.md#", readme)
        self.assertIn('channel = "1.96.0"', (dist / "rust-toolchain.toml").read_text())
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            self.assertTrue((dist / name).is_file())

    def test_documented_builds_start_from_an_empty_environment(self):
        # A command copied from the guides must not hand the reader's shell variables
        # (proxy credentials included) to build scripts or tests, and must not download.
        pages = ("START.md", "START.zh-TW.md", "guide/demo.md", "guide/streaming.md", "guide/streaming.zh-TW.md")
        seen = {}
        for page in pages:
            text = (wizard.ROOT / "docs" / page).read_text()
            for block in re.findall(r"^```(?:sh|bash)\n(.*?)^```", text, re.S | re.M):
                for command in block.replace("\\\n", " ").replace("&&", "\n").splitlines():
                    words = command.split()
                    if "cargo" not in words:
                        continue
                    step = words[words.index("cargo") + 1]
                    if step == "fetch" or step.startswith("-"):
                        continue
                    seen[page] = seen.get(page, 0) + 1
                    at = words.index("cargo")
                    self.assertEqual(words[:2], ["env", "-i"], f"{page}: {command}")
                    self.assertIn(words[at + 1], ("test", "build"), command)
                    self.assertIn("--locked", words[at:], command)
                    self.assertIn("--offline", words[at:], command)
                    kept = [word.split("=", 1) for word in words[2:at]]
                    names = [name for name, value in kept if value == f'"${name}"']
                    self.assertEqual(names[:2], ["HOME", "PATH"], command)
                    fixed = dict(pair for pair in kept if pair[0] not in names)
                    self.assertLessEqual(set(fixed), {"CARGO_PROFILE_DEV_DEBUG"}, command)
                    with patch.dict(os.environ, {name: "x" for name in names}, clear=True):
                        self.assertEqual(set(wizard.build_env()), set(names), command)
                    self.assertFalse(set(names) & set(wizard.NETWORK), command)
        self.assertEqual(seen, {"START.md": 2, "START.zh-TW.md": 1, "guide/demo.md": 2,
                                "guide/streaming.md": 1, "guide/streaming.zh-TW.md": 1})

    def test_missing_tools_only_suggest_rustup_environment_for_rust(self):
        for missing in ("cargo", "rustc", "make"):
            with self.subTest(tool=missing), patch.object(
                wizard.shutil, "which", side_effect=lambda name: None if name == missing else name
            ), patch.object(wizard.subprocess, "run") as run, self.assertRaises(wizard.Stop) as exc:
                wizard.tools()
            run.assert_not_called()
            self.assertIn(missing, str(exc.exception))
            self.assertEqual('. "$HOME/.cargo/env"' in str(exc.exception), missing != "make")

    def test_root_probe_stops_with_account_guidance(self):
        with patch.object(sys, "argv", ["first_run.py", "isolation"]), patch.object(
            wizard.os, "geteuid", return_value=0
        ), patch.object(wizard.os, "umask"), patch.object(wizard, "check_fixture") as probe:
            with self.assertRaisesRegex(wizard.Stop, "without sudo"):
                wizard.main()
            probe.assert_not_called()

    def test_diagnoses_isolation_without_raw_output_or_tokens(self):
        for fragment, hint in [(b'Failed RTM_NEWADDR', 'loopback'),
                               (b'Failed to create NETLINK_ROUTE socket', 'NETLINK_ROUTE'),
                               (b"Can't mount proc on /newroot/proc", '/proc'),
                               (b'Creating new namespace failed', 'namespace'),
                               (b'other', 'isolation')]:
            error = fragment + b': ' + SECRET.encode()
            with patch.object(Path, 'is_file', return_value=True), \
                 patch.object(wizard.subprocess, 'run', return_value=wizard.subprocess.CompletedProcess(
                     [], 1, b'', error)) as call, self.assertRaises(wizard.Stop) as exc:
                wizard.probe(Path('/tmp/example'))
            self.assertIn(hint, str(exc.exception))
            self.assertIn("Keep system protections enabled", str(exc.exception))
            self.assertIn("docs/START.md", str(exc.exception))
            self.assertNotIn(SECRET, str(exc.exception))
            self.assertEqual(call.call_args.kwargs["env"], {"PATH": "/usr/bin:/bin", "TELEGRAM_BOT_TOKEN": "dummy"})

    def test_demo_fetch_only_receives_network_options(self):
        env = dict(HOME="/example", PATH="/usr/bin", https_proxy="http://proxy.invalid",
                   SSL_CERT_FILE="/certs/ca.pem", CARGO_HTTP_PROXY_CAINFO="/certs/proxy.pem",
                   TELEGRAM_BOT_TOKEN=SECRET, OPENAI_API_KEY=SECRET, RUSTC_WRAPPER="unknown")
        events = []
        def fake(args, **kwargs):
            events.append((args, kwargs['env']))
            child = MagicMock()
            child.__enter__.return_value = child
            child.returncode = 0
            child.communicate.return_value = (b"Hello -> supervisor -> Demo received", b"")
            return child
        with patch.dict(os.environ, env, clear=True), patch.object(wizard.subprocess, 'Popen', side_effect=fake), \
             patch.object(sys, 'stdout'):
            wizard.demo(True)
        self.assertEqual([a[:2] for a, _ in events], [['cargo','fetch'],['cargo','test']])
        for a, e in events:
            self.assertIn('--locked', a)
            self.assertFalse(set(e) & {'TELEGRAM_BOT_TOKEN', 'OPENAI_API_KEY', 'RUSTC_WRAPPER'})
        self.assertEqual(events[0][1]['https_proxy'], env['https_proxy'])
        self.assertEqual(events[0][1]['CARGO_HTTP_CAINFO'], env['SSL_CERT_FILE'])
        self.assertEqual(events[0][1]['CARGO_HTTP_PROXY_CAINFO'], env['CARGO_HTTP_PROXY_CAINFO'])
        self.assertIn('--offline', events[1][0])
        self.assertEqual(events[1][1]['KAGE_DEMO_FIXTURE'], '1')
        self.assertFalse(set(events[1][1]) & {'https_proxy','SSL_CERT_FILE','CARGO_HTTP_CAINFO','CARGO_HTTP_PROXY_CAINFO'})

    def test_failed_fetch_never_echoes_proxy_credentials(self):
        with patch.dict(os.environ, dict(HTTPS_PROXY=SECRET), clear=True), \
             patch.object(wizard.subprocess, 'Popen') as popen, \
             patch.object(sys, 'stderr') as err, patch.object(sys, 'stdout') as out:
            child = popen.return_value.__enter__.return_value
            child.returncode = 1
            child.communicate.return_value = (SECRET.encode(), b'TLS error ' + SECRET.encode())
            with self.assertRaises(wizard.Stop) as exc:
                wizard.demo(False)
            self.assertIn("proxy", str(exc.exception))
            self.assertNotIn(SECRET, str(exc.exception) + str(err.mock_calls) + str(out.mock_calls))
            self.assertEqual(popen.call_count, 1)

    def test_offline_skips_fetch_and_protects_build(self):
        with patch.dict(os.environ, {"CARGO_NET_OFFLINE": "true", "HTTPS_PROXY": SECRET}, clear=True), \
             patch.object(wizard, "cargo", return_value=(0, b"Hello -> supervisor -> Demo received", b"")) as run, \
             patch.object(sys, "stdout"):
            wizard.demo(False)
        run.assert_called_once()
        command, env = run.call_args.args
        self.assertEqual(command[:2], ["cargo", "test"])
        self.assertIn("--offline", command)
        self.assertIn("--message-format=short", command[:command.index("--")])
        self.assertEqual(env["KAGE_DEMO_FIXTURE"], "0")
        self.assertNotIn(SECRET, str(env))

    def test_network_allowlist_and_explicit_cargo_ca(self):
        with patch.dict(os.environ, {key: "value" for key in wizard.NETWORK}, clear=True):
            os.environ.update(CARGO_HTTP_CAINFO="/cargo.pem", SSL_CERT_FILE="/other.pem",
                              TELEGRAM_BOT_TOKEN=SECRET, ANTHROPIC_API_KEY=SECRET)
            self.assertTrue(set(wizard.NETWORK).issubset(wizard.fetch_env()))
            self.assertEqual(wizard.fetch_env()["CARGO_HTTP_CAINFO"], "/cargo.pem")
            self.assertNotIn(SECRET, str(wizard.fetch_env()))
            self.assertFalse(set(wizard.NETWORK).intersection(wizard.build_env()))

    def test_setup_stops_before_asking_for_secrets_on_failed_isolation(self):
        with tempfile.TemporaryDirectory() as home, contextlib.ExitStack() as stack:
            enter = stack.enter_context
            enter(patch.dict(os.environ, {"HOME": home}, clear=True))
            enter(patch.object(sys, "argv", ["first_run.py", "setup"]))
            enter(patch.object(wizard.os, "umask"))
            enter(patch.object(wizard.os, "geteuid", return_value=1001))
            for stream in (sys.stdin, sys.stderr):
                enter(patch.object(stream, "isatty", return_value=True))
            enter(patch.object(wizard, "tools"))
            enter(patch.object(wizard, "check_fixture", side_effect=wizard.Stop("isolation failed")))
            ask = enter(patch.object(wizard.getpass, "getpass"))
            request = enter(patch.object(wizard, "request"))
            with self.assertRaisesRegex(wizard.Stop, "isolation failed"):
                wizard.main()
            ask.assert_not_called()
            request.assert_not_called()
            self.assertFalse((Path(home) / "kage-demo-data").exists())

    def test_small_volume_stops_before_fetch_for_demo_and_setup(self):
        for fixture in (False, True):
            with tempfile.TemporaryDirectory() as tmp, patch.object(wizard, "ROOT", Path(tmp)), \
                 patch.object(wizard.shutil, "disk_usage", return_value=MagicMock(free=512*1024**2)), \
                 patch.object(wizard, "cargo", return_value=(0, b"Hello -> supervisor -> Demo received", b"")) as call:
                (Path(tmp) / "target").mkdir()
                with self.assertRaisesRegex(wizard.Stop, "Move.*project"):
                    wizard.demo(fixture)
                call.assert_not_called()

    def test_room_for_incremental_build_and_fresh_estimate(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(wizard, "ROOT", Path(tmp)), \
             patch.object(wizard.shutil, "disk_usage") as usage, patch.object(sys, "stdout"), \
             patch.dict(os.environ, {"CARGO_NET_OFFLINE": "1"}), \
             patch.object(wizard, "cargo", return_value=(0, b"Hello -> supervisor -> Demo received", b"")) as run:
            usage.return_value.free = 3 * 1024**3
            wizard.demo(False)
            target = Path(tmp) / "target"
            target.mkdir()
            usage.return_value.free = 512 * 1024**2
            (target / "debug").mkdir()
            (target / "debug/kage").write_bytes(b"built")
            wizard.demo(False)
            self.assertEqual(run.call_count, 2)
            usage.assert_called_with(target)

    def test_interrupted_build_counts_allocated_dependencies_once(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(wizard, "ROOT", Path(tmp)), \
             patch.object(wizard.shutil, "disk_usage") as usage, patch("sys.stdout"), \
             patch.dict(os.environ, {"CARGO_NET_OFFLINE": "1"}), \
             patch.object(wizard, "cargo", return_value=(0, b"Hello -> supervisor -> Demo received", b"")) as run:
            deps = Path(tmp) / "target/debug/deps"
            deps.mkdir(parents=True)
            dep = deps / "libsample-123.rlib"
            dep.write_bytes(b"x" * 8192)
            allocated = dep.stat().st_blocks * 512
            if not allocated:
                self.skipTest("No physical allocation information")
            (deps / "liblink-123.rlib").symlink_to(dep)
            os.link(dep, deps / "libcopy-123.rlib")
            usage.return_value.free = 1536 * 1024**2 - allocated - 1
            with self.assertRaisesRegex(wizard.Stop, "Move.*project"):
                wizard.demo(False)
            run.assert_not_called()
            usage.return_value.free += 1
            wizard.demo(False)
            run.assert_called_once()

    def test_isolation_only_probes_without_toolchain_or_credentials(self):
        with patch.object(sys, "argv", ["first_run.py", "isolation"]), \
             patch.object(wizard.os, "umask"), patch.object(wizard.os, "geteuid", return_value=1000), \
             patch.object(wizard, "tools") as tools, \
             patch.object(wizard, "check_fixture", side_effect=wizard.Stop("blocked")) as check, \
             patch.object(wizard, "request") as request, patch.object(wizard, "demo") as demo:
            with self.assertRaisesRegex(wizard.Stop, "blocked"):
                wizard.main()
            check.assert_called_once_with()
            tools.assert_not_called()
            request.assert_not_called()
            demo.assert_not_called()

    def test_isolation_success_stops_before_build(self):
        with patch.object(sys, "argv", ["first_run.py", "isolation"]), \
             patch.object(wizard.os, "umask"), patch.object(wizard.os, "geteuid", return_value=1000), \
             patch.object(wizard, "check_fixture") as check, patch.object(wizard, "tools") as tools, \
             patch.object(wizard, "demo") as demo:
            wizard.main()
            check.assert_called_once_with()
            tools.assert_not_called()
            demo.assert_not_called()
