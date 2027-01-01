"""Tests for scripts/pr.sh — enforce PR base is always develop."""

import os
import subprocess
from pathlib import Path

import pytest

PR_SCRIPT = Path(__file__).parent.parent / "scripts" / "pr.sh"


class TestPrScript:
    """pr.sh must enforce --base develop and block PRs from protected branches."""

    def test_script_exists(self):
        assert PR_SCRIPT.exists(), "scripts/pr.sh must exist"

    def test_script_is_executable(self):
        assert PR_SCRIPT.stat().st_mode & 0o111, "scripts/pr.sh must be executable"

    def test_contains_base_develop(self):
        """Script must hardcode --base develop."""
        content = PR_SCRIPT.read_text(encoding="utf-8")
        assert "--base develop" in content

    def test_blocks_pr_from_main(self):
        """Should refuse to open PR when on main branch."""
        result = subprocess.run(
            ["bash", str(PR_SCRIPT), "--dry-run", "--branch", "main"],
            capture_output=True, text=True,
        )
        assert result.returncode == 1
        assert "禁止" in result.stdout or "禁止" in result.stderr

    def test_blocks_pr_from_develop(self):
        """Should refuse to open PR from develop (develop→develop makes no sense)."""
        result = subprocess.run(
            ["bash", str(PR_SCRIPT), "--dry-run", "--branch", "develop"],
            capture_output=True, text=True,
        )
        assert result.returncode == 1

    def test_allows_feature_branch(self, tmp_path):
        """Should proceed (dry-run) on a feature branch."""
        result = subprocess.run(
            ["bash", str(PR_SCRIPT), "--dry-run", "--branch", "feat/test"],
            capture_output=True, text=True,
            # hermetic: the privacy gate must not read the real data dir
            env={**os.environ, "KAGE_V3_DATA_DIR": str(tmp_path)},
        )
        assert result.returncode == 0
        assert "--base develop" in result.stdout

    def test_auto_body_when_none_provided(self):
        """Script must call pr_body.py to generate a body when caller didn't pass --body."""
        content = PR_SCRIPT.read_text(encoding="utf-8")
        assert "pr_body.py" in content, \
            "pr.sh must invoke pr_body.py to generate PR description"
        assert "--body" in content

    def test_skips_auto_body_when_user_passes_body(self):
        """Script must detect --body / --body-file / --fill and skip auto generation."""
        content = PR_SCRIPT.read_text(encoding="utf-8")
        # All three opt-out flags must be checked
        assert "--body" in content
        assert "--body-file" in content
        assert "--fill" in content

    def test_auto_title_from_first_commit(self):
        """Script must auto-derive --title from the first commit on the branch."""
        content = PR_SCRIPT.read_text(encoding="utf-8")
        assert "--title" in content
        # Must use git log to derive title
        assert "git log" in content

    def test_auto_title_survives_a_long_branch(self, tmp_path):
        """The auto title must not die when the commit list is longer than a pipe holds.

        `git log … | head -1` under `set -o pipefail`: head exits after the first line,
        git is still writing, gets SIGPIPE (141) and the whole script exits 141 before
        the review gate — on short branches it happened only now and then (11/29). A
        branch whose subjects add up to far more than a pipe holds makes it happen every
        time, so this would fail on every run with the old line.
        """
        repo = tmp_path / "repo"
        repo.mkdir()
        git_env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.com",
                   "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.com"}
        subprocess.run(["git", "init", "-q", "-b", "feat/x", str(repo)], check=True, env=git_env)
        n = 2000
        stream = []
        for i in range(1, n + 1):
            msg = f"commit {i:04d} " + "x" * 100 + "\n"
            stream.append(f"commit refs/heads/feat/x\nmark :{i}\n"
                          f"committer t <t@example.com> {1700000000 + i} +0800\n"
                          f"data {len(msg.encode())}\n{msg}")
            if i > 1:
                stream.append(f"from :{i - 1}\n")
            stream.append("\n")
        subprocess.run(["git", "fast-import", "--quiet"], input="".join(stream), text=True,
                       cwd=repo, check=True, env=git_env)
        root = subprocess.run(["git", "rev-list", "--max-parents=0", "feat/x"], cwd=repo,
                              capture_output=True, text=True, check=True).stdout.strip()
        subprocess.run(["git", "update-ref", "refs/remotes/origin/develop", root], cwd=repo,
                       check=True)
        subprocess.run(["git", "checkout", "-q", "feat/x"], cwd=repo, check=True)
        # every subject on the branch, oldest first: well over a 64 KiB pipe
        listed = subprocess.run(["git", "log", "--reverse", "--pretty=format:%s",
                                 "origin/develop..HEAD"], cwd=repo, capture_output=True,
                                text=True, check=True).stdout
        assert len(listed) > 3 * 65536
        result = subprocess.run(
            ["bash", str(PR_SCRIPT), "--dry-run", "--", "--body", "b"],
            capture_output=True, text=True, cwd=repo,
            env={**os.environ, "KAGE_V3_DATA_DIR": str(tmp_path), "KAGE_SKIP_CHANGELOG": "1"},
        )
        assert result.returncode == 0, (result.returncode, result.stderr[-2000:])
        first = "commit 0002 " + "x" * 100
        assert f"--title {first}" in result.stdout, result.stdout[-500:]

    def test_aborts_when_pr_body_fails(self):
        """pr.sh must hard-exit if pr_body.py returns non-zero (sensitive content)."""
        content = PR_SCRIPT.read_text(encoding="utf-8")
        # Must check exit status of pr_body.py and abort, not swallow the error
        assert "exit 2" in content or "exit 1" in content
        # Must not have the old "|| echo" fallback that hid errors
        assert "auto body generation failed" not in content


class TestVersionBumpGate:
    """2026-09-06: the restart notice reads CHANGELOG entries between the
    last-seen and the current version. The 8/19 gate checked CHANGELOG but
    not the bump, so ten entries (0.0.103-0.0.112) shipped unannounced.
    The logic lives in scripts/check_version_bump.sh, shared by pr.sh and
    the CI version-gate job. Per the 8/2 mutation lesson, assert at the
    CALL SITES — a correct script nobody invokes guards nothing."""

    GATE = Path(__file__).parent.parent / "scripts" / "check_version_bump.sh"
    CI = Path(__file__).parent.parent / ".github" / "workflows" / "ci.yml"

    def test_gate_script_requires_a_new_fragment(self):
        """2026-10-25: the gate no longer asks for a Cargo.toml bump (that one
        line was the only thing #313-#318 conflicted on). It asks for a NEW
        changelog.d/ fragment numbered above the base. Behaviour is covered
        end-to-end in test_version_fragments.py; this pins the command so a
        refactor cannot quietly drop the "added files only" filter."""
        content = self.GATE.read_text(encoding="utf-8")
        code = "\n".join(l for l in content.splitlines() if not l.lstrip().startswith("#"))
        assert "--diff-filter=A" in code and "changelog.d" in code, "gate must look for ADDED fragments"
        assert "max_version_at_ref" in code, "gate must compare against the base's highest version"

    def test_pr_sh_invokes_the_gate(self):
        """Call-site guard: pr.sh must actually run the shared script."""
        content = PR_SCRIPT.read_text(encoding="utf-8")
        assert "check_version_bump.sh" in content, "pr.sh no longer invokes the version gate"

    def test_ci_runs_the_same_gate_on_develop_prs(self):
        """Call-site guard: the server-side copy. PRs to develop must trigger
        CI, and the version-gate job must run the SAME shared script."""
        content = self.CI.read_text(encoding="utf-8")
        assert "[main, develop]" in content, "pull_request must trigger on develop PRs, or feature PRs get no CI at all"
        assert "version-gate" in content, "ci.yml must define the version-gate job"
        assert "check_version_bump.sh" in content, "CI must run the same shared script as pr.sh (no drifting duplicate logic)"

    def test_gate_honours_local_skip_hatch(self):
        """KAGE_SKIP_CHANGELOG=1 (a genuine no-behaviour PR) skips the gate
        in the shared script itself — but CI never sets it."""
        content = self.GATE.read_text(encoding="utf-8")
        assert "KAGE_SKIP_CHANGELOG" in content

    def test_gate_degrades_gracefully_without_base_ref(self):
        """Shallow checkouts (CI test job) have no origin/develop. The gate
        must skip loudly with exit 0 there — the real enforcement lives in
        the CI version-gate job, whose fetch-depth:0 + rev-parse step
        guarantees the base exists. Regression: exit 128 on CI (2026-09-06)."""
        result = subprocess.run(
            ["bash", str(self.GATE), "origin/definitely-not-a-ref"],
            capture_output=True, text=True,
        )
        assert result.returncode == 0, result.stderr
        assert "不存在" in result.stdout

