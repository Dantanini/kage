"""Tests for notify module — shared Telegram notification utilities."""

from unittest.mock import patch, MagicMock

import pytest

from tg_notify import build_memory_save_message, send_telegram_message


class TestBuildMemorySaveMessage:
    """Build notification message for memory auto-save events."""

    def test_success_message_contains_indicator(self):
        msg = build_memory_save_message(success=True, qa_count=3)
        assert "✓" in msg or "success" in msg.lower() or "完成" in msg

    def test_success_message_contains_qa_count(self):
        msg = build_memory_save_message(success=True, qa_count=5)
        assert "5" in msg

    def test_failure_message_contains_error(self):
        msg = build_memory_save_message(success=False, error="Claude timeout")
        assert "Claude timeout" in msg

    def test_failure_message_has_fail_indicator(self):
        msg = build_memory_save_message(success=False, error="timeout")
        assert "✗" in msg or "fail" in msg.lower() or "失敗" in msg

    def test_zero_qa_count(self):
        msg = build_memory_save_message(success=True, qa_count=0)
        # Should still produce a valid message
        assert isinstance(msg, str) and len(msg) > 0


class TestSendTelegramMessage:
    """send_telegram_message sends via Telegram Bot API."""

    @patch("tg_notify.urllib.request.urlopen")
    def test_sends_request(self, mock_urlopen):
        mock_urlopen.return_value = MagicMock()
        send_telegram_message("test message", token="fake-token", chat_id="123")
        mock_urlopen.assert_called_once()

    @patch("tg_notify.urllib.request.urlopen")
    def test_request_contains_message(self, mock_urlopen):
        mock_urlopen.return_value = MagicMock()
        send_telegram_message("hello world", token="fake-token", chat_id="123")
        call_args = mock_urlopen.call_args
        request = call_args[0][0]
        assert b"hello world" in request.data

    @patch("tg_notify.urllib.request.urlopen", side_effect=Exception("network error"))
    def test_network_error_does_not_raise(self, mock_urlopen):
        """Notification failure should not crash the bot."""
        # Should not raise
        send_telegram_message("test", token="fake-token", chat_id="123")

    def test_missing_token_skips(self):
        """No token = no request, no crash."""
        # Should not raise
        send_telegram_message("test", token="", chat_id="123")


@pytest.mark.parametrize("tool", ["daily", "task", "deploy"])
def test_notification_uses_external_settings(tool, tmp_path, monkeypatch):
    import json
    import os

    monkeypatch.setenv("KAGE_V3_DATA_DIR", str(tmp_path))
    for key in ("TELEGRAM_BOT_TOKEN", "TELEGRAM_ADMIN_ID"):
        monkeypatch.delenv(key, raising=False)
    value = "sample-notification"
    (tmp_path / ".env").write_text(f'TELEGRAM_BOT_TOKEN="{value}"\nTELEGRAM_ADMIN_ID=17\n')
    from scripts import notify, task_done
    import auto_deploy

    with patch("urllib.request.urlopen") as send:
        if tool == "daily":
            notify.send("morning")
        elif tool == "task":
            assert task_done.send_task_done("branch", "done", [], "test")
        else:
            auto_deploy.send_telegram("done")
        send.assert_called_once()
        req = send.call_args.args[0]
        assert req.full_url.endswith(f"/bot{value}/sendMessage")
        assert json.loads(req.data)["chat_id"] == 17
    assert "TELEGRAM_BOT_TOKEN" not in os.environ


@pytest.mark.parametrize("tool", ["daily", "task", "shared"])
def test_notification_errors_hide_details(tool, monkeypatch, caplog, capsys):
    monkeypatch.setenv("TELEGRAM_BOT_TOKEN", "test-value")
    monkeypatch.setenv("TELEGRAM_ADMIN_ID", "17")
    from scripts import notify, task_done

    with patch("urllib.request.urlopen", side_effect=OSError("private-request")) as call:
        if tool == "daily":
            monkeypatch.setattr("sys.argv", ["notify.py", "evening"])
            with pytest.raises(SystemExit) as result:
                notify.main()
            assert result.value.code == 1
        elif tool == "task":
            assert not task_done.send_task_done("branch", "done", [], "test")
        else:
            assert not send_telegram_message("done", "test-value", "17")
        call.assert_called_once()
    log = caplog.text + capsys.readouterr().err
    assert "OSError" in log and "private-request" not in log


def test_notification_precedence_and_no_checkout_fallback(tmp_path, monkeypatch):
    from scripts.notification_config import notification_settings

    monkeypatch.chdir(tmp_path)
    monkeypatch.delenv("KAGE_V3_DATA_DIR", raising=False)
    for name in ("TELEGRAM_BOT_TOKEN", "TELEGRAM_ADMIN_ID"):
        monkeypatch.delenv(name, raising=False)
    (tmp_path / ".env").write_text("TELEGRAM_ADMIN_ID=29\n")
    assert notification_settings() == ("", "")
    monkeypatch.setenv("KAGE_V3_DATA_DIR", str(tmp_path))
    monkeypatch.setenv("TELEGRAM_BOT_TOKEN", "env-setting")
    assert notification_settings() == ("env-setting", "29")
    assert notification_settings("explicit", "31") == ("explicit", "31")
