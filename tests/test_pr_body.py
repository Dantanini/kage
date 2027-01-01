"""Tests for scripts/pr_body.py — auto-generate PR description from commits + diff."""

import importlib.util
import subprocess
import sys
from pathlib import Path
from unittest.mock import patch, MagicMock

import pytest

# Load pr_body module from scripts/
spec = importlib.util.spec_from_file_location(
    "pr_body", Path(__file__).resolve().parent.parent / "scripts" / "pr_body.py"
)


def _load_module():
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestGenerateBody:
    """generate_body uses the project's standard PR template."""

    @patch("subprocess.run")
    def test_includes_summary_section(self, mock_run):
        pr_body = _load_module()
        # log, diff --stat, diff --name-only (test files)
        mock_run.side_effect = [
            MagicMock(stdout="- fix: add foo\n- fix: add bar\n", returncode=0),
            MagicMock(stdout=" foo.py | 5 +++++\n bar.py | 3 +++\n", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        body = pr_body.generate_body()

        assert "## Summary" in body
        assert "fix: add foo" in body
        assert "fix: add bar" in body

    @patch("subprocess.run")
    def test_includes_diff_stats_section(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="- fix: x\n", returncode=0),
            MagicMock(stdout=" foo.py | 5 +++++\n 1 file changed, 5 insertions(+)\n", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        body = pr_body.generate_body()

        assert "## Diff stats" in body
        assert "foo.py" in body

    @patch("subprocess.run")
    def test_includes_test_plan_section(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="- fix: x\n", returncode=0),
            MagicMock(stdout=" foo.py | 1 +\n", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        body = pr_body.generate_body()

        assert "## Test plan" in body
        assert "[ ] CI passes" in body

    @patch("subprocess.run")
    def test_test_plan_counts_test_files_when_changed(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="- fix: x\n", returncode=0),
            MagicMock(stdout=" foo.py | 1 +\n", returncode=0),
            MagicMock(stdout="tests/test_foo.py\ntests/test_bar.py\n", returncode=0),
        ]

        body = pr_body.generate_body()

        assert "2 test file(s) changed" in body

    @patch("subprocess.run")
    def test_test_plan_says_no_test_changes_when_none(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="- docs: x\n", returncode=0),
            MagicMock(stdout=" README.md | 1 +\n", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        body = pr_body.generate_body()

        assert "no test changes" in body

    @patch("subprocess.run")
    def test_includes_claude_code_attribution(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="- x\n", returncode=0),
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        body = pr_body.generate_body()

        assert "Claude Code" in body
        assert "claude.com/claude-code" in body

    @patch("subprocess.run")
    def test_handles_no_commits(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        body = pr_body.generate_body()

        # Should still produce a Test plan + attribution
        assert "## Test plan" in body
        assert "Claude Code" in body

    @patch("subprocess.run")
    def test_uses_origin_develop_by_default(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        pr_body.generate_body()

        first_call_args = " ".join(mock_run.call_args_list[0].args[0])
        assert "origin/develop..HEAD" in first_call_args

    @patch("subprocess.run")
    def test_diff_uses_triple_dot_so_stale_branch_does_not_appear_to_revert(self, mock_run):
        """diff stats must use `A...HEAD` (merge-base) not `A..HEAD`."""
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        pr_body.generate_body()

        diff_call_args = " ".join(mock_run.call_args_list[1].args[0])
        assert "origin/develop...HEAD" in diff_call_args

    @patch("subprocess.run")
    def test_custom_base_ref(self, mock_run):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        pr_body.generate_body(base_ref="origin/main")

        first_call_args = " ".join(mock_run.call_args_list[0].args[0])
        assert "origin/main..HEAD" in first_call_args


class TestCli:
    """Running pr_body.py as a CLI prints the generated body to stdout."""

    def test_runs_as_script(self, tmp_path):
        """Smoke test: pr_body.py runs and prints something (in current repo)."""
        script = Path(__file__).resolve().parent.parent / "scripts" / "pr_body.py"
        result = subprocess.run(
            [sys.executable, str(script)],
            capture_output=True, text=True, cwd=str(script.parent.parent),
        )
        # Even if no commits / no remote, exit 0 with something printed
        assert result.returncode == 0


class TestSensitiveScanner:
    """scan_for_sensitive must catch every documented leak vector."""

    # Tokens are synthesized at runtime via string concatenation so the
    # source file itself doesn't contain literal-looking secrets that
    # gitleaks (or other secret scanners) would flag.

    def test_telegram_bot_token_detected(self):
        pr_body = _load_module()
        fake_token = "1234567890" + ":" + ("X" * 35)  # matches \d+:[A-Za-z0-9_-]{30,}
        hits = pr_body.scan_for_sensitive(f"before {fake_token} after")
        assert any(l == "telegram_bot_token" for l, _ in hits)

    def test_anthropic_key_detected(self):
        pr_body = _load_module()
        fake_key = "sk-" + "ant-" + "api03-" + ("Y" * 25)
        hits = pr_body.scan_for_sensitive(f"key={fake_key}")
        assert any(l == "anthropic_key" for l, _ in hits)

    def test_github_token_detected(self):
        pr_body = _load_module()
        fake_token = "ghp" + "_" + ("Z" * 30)
        hits = pr_body.scan_for_sensitive(f"token: {fake_token}")
        assert any(l == "github_token" for l, _ in hits)

    def test_aws_access_key_detected(self):
        pr_body = _load_module()
        fake_key = "AKIA" + ("ABCDEFGHIJ123456")  # 16 uppercase chars
        hits = pr_body.scan_for_sensitive(fake_key)
        assert any(l == "aws_access_key" for l, _ in hits)

    def test_configured_display_names_detected(self, tmp_path):
        """Real names are read from the live config, never hard-coded here.

        """
        pr_body = _load_module()
        (tmp_path / "config.yaml").write_text(
            "roles:\n"
            "  owner:\n"
            "    display_name: 阿貓\n"
            "  partner:\n"
            '    display_name: "阿狗"\n',
            encoding="utf-8",
        )
        hits = pr_body.scan_for_sensitive("感謝 阿狗 回報這個 bug", data_dir=str(tmp_path))
        labels = dict(hits)
        assert "configured_display_names" in labels, hits
        assert labels["configured_display_names"] == ["阿狗"]

    def test_role_identifiers_are_not_flagged(self, tmp_path):
        """The regression this change exists to fix.

        A PR describing the permission model unavoidably says "partner" — it
        is the role key in config.yaml and appears all over the source.
        Blocking it protected nothing and blocked every such PR.
        """
        pr_body = _load_module()
        (tmp_path / "config.yaml").write_text(
            "roles:\n  owner:\n    display_name: 阿貓\n", encoding="utf-8"
        )
        body = "let the partner role tune effort for the agents it can address"
        assert pr_body.scan_for_sensitive(body, data_dir=str(tmp_path)) == []

    def test_missing_config_does_not_crash_the_scan(self, tmp_path):
        """CI and fresh clones have no data dir; the scan must still run."""
        pr_body = _load_module()
        assert pr_body.scan_for_sensitive("anything", data_dir=str(tmp_path / "nope")) == []

    def test_short_names_are_ignored(self, tmp_path):
        """A one-character display name would match inside ordinary words."""
        pr_body = _load_module()
        (tmp_path / "config.yaml").write_text(
            "roles:\n  owner:\n    display_name: A\n", encoding="utf-8"
        )
        assert pr_body.scan_for_sensitive("A quick fix", data_dir=str(tmp_path)) == []

    def test_personal_dirs_detected(self):
        pr_body = _load_module()
        for path in ["interview/", "profile/", "private-notes/", "面試練習"]:
            hits = pr_body.scan_for_sensitive(f"reference to {path} file")
            assert hits, f"missed: {path}"

    def test_recruiting_targets_detected(self):
        pr_body = _load_module()
        hits = pr_body.scan_for_sensitive("interviewing at ExampleCo next week")
        assert any(l == "recruiting_targets" for l, _ in hits)

    def test_user_paths_detected(self):
        pr_body = _load_module()
        hits = pr_body.scan_for_sensitive("file at /home/" + "test-user/kage/foo.py")
        assert any(l == "user_paths" for l, _ in hits)

    def test_clean_text_returns_no_hits(self):
        pr_body = _load_module()
        text = (
            "## Summary\n\n"
            "- fix: handle async timeout in restart flow\n"
            "- add tests for memory branch guard\n\n"
            "## Test plan\n- [x] 421 tests pass\n"
        )
        assert pr_body.scan_for_sensitive(text) == []


class TestMainHardFails:
    """main() must exit non-zero and print to stderr if body is sensitive."""

    @patch("subprocess.run")
    def test_main_exits_with_error_on_sensitive_content(self, mock_run, capsys):
        pr_body = _load_module()
        # Inject a sensitive commit message into the auto-generated body
        mock_run.side_effect = [
            MagicMock(stdout="- fix: stop leaking interview/ notes\n", returncode=0),
            MagicMock(stdout=" foo.py | 1 +\n", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        with pytest.raises(SystemExit) as excinfo:
            pr_body.main()

        assert excinfo.value.code == 2
        captured = capsys.readouterr()
        assert "sensitive" in captured.err.lower()
        assert "personal_dirs" in captured.err

    @patch("subprocess.run")
    def test_main_outputs_body_when_clean(self, mock_run, capsys):
        pr_body = _load_module()
        mock_run.side_effect = [
            MagicMock(stdout="- fix: clean commit message\n", returncode=0),
            MagicMock(stdout=" foo.py | 1 +\n", returncode=0),
            MagicMock(stdout="", returncode=0),
        ]

        pr_body.main()
        out = capsys.readouterr().out
        assert "## Summary" in out
        assert "clean commit message" in out
