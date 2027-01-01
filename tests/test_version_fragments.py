"""Version fragments (changelog.d/) — 2026-10-25.

Why this exists: every PR used to bump the same `version = ` line in
Cargo.toml / Cargo.lock. Two PRs open at once = a guaranteed conflict the
moment either merges (10/25 08:3x: #312 merged, #313-#318 all CONFLICTING,
and the ONLY conflicting hunks were those version lines).

New scheme, exercised end-to-end here on throwaway git repos:
  - each PR adds `changelog.d/v0.0.N-<slug>.md` instead of touching
    Cargo.toml / CHANGELOG.md — a new file never conflicts;
  - scripts/next_version.sh hands out N = max(develop, every OPEN PR) + 1;
  - scripts/check_version_bump.sh (pr.sh + CI) requires such a fragment;
  - scripts/pr_conflicts.sh dry-merges OPEN PRs in order and names the
    files that would collide.

`gh` is replaced by a fake on PATH that prints a canned `gh pr list` JSON,
so the "another OPEN PR already took this number" path is tested without
GitHub.
"""

import json
import os
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).parent.parent
GATE = ROOT / "scripts" / "check_version_bump.sh"
NEXT = ROOT / "scripts" / "next_version.sh"
CONFLICTS = ROOT / "scripts" / "pr_conflicts.sh"
CI = ROOT / ".github" / "workflows" / "ci.yml"


def git(repo, *args):
    return subprocess.run(
        ["git", *args], cwd=repo, check=True, capture_output=True, text=True
    ).stdout


def write(repo, rel, text):
    p = repo / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text, encoding="utf-8")


def commit(repo, msg):
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "-m", msg)


@pytest.fixture
def repo(tmp_path):
    """develop at v0.0.170 (old-style: Cargo.toml + CHANGELOG.md), with an
    `origin/develop` remote-tracking ref pointing at it, checked out on a
    feature branch."""
    r = tmp_path / "repo"
    r.mkdir()
    git(r, "init", "-q", "-b", "develop")
    git(r, "config", "user.email", "t@t")
    git(r, "config", "user.name", "t")
    write(r, "Cargo.toml", '[package]\nname = "kage"\nversion = "0.0.170"\n')
    write(r, "CHANGELOG.md", "# Changelog\n\n## v0.0.169 - 2026-10-25\n\n- a\n## v0.0.170 - 2026-10-25\n\n- b\n")
    write(r, "changelog.d/README.md", "fragments live here\n")
    write(r, "src/a.rs", "fn a() {}\n")
    commit(r, "base")
    git(r, "update-ref", "refs/remotes/origin/develop", "HEAD")
    git(r, "checkout", "-q", "-b", "feat/x")
    return r


@pytest.fixture
def fake_gh(tmp_path):
    """A `gh` that answers `gh pr list ... --json ...` from a JSON file."""
    bindir = tmp_path / "bin"
    bindir.mkdir()
    data = tmp_path / "gh.json"
    data.write_text("[]", encoding="utf-8")
    gh = bindir / "gh"
    gh.write_text(
        '#!/bin/bash\n'
        'if [ -n "${FAKE_GH_FAIL:-}" ]; then echo "gh: auth required" >&2; exit 1; fi\n'
        f'cat "{data}"\n',
        encoding="utf-8",
    )
    gh.chmod(0o755)

    def set_prs(prs):
        data.write_text(json.dumps(prs), encoding="utf-8")

    env = dict(os.environ)
    env["PATH"] = f"{bindir}:{env['PATH']}"
    env.pop("KAGE_SKIP_CHANGELOG", None)
    env.pop("GITHUB_HEAD_REF", None)
    return env, set_prs


def run(script, repo, env, *args):
    return subprocess.run(
        ["bash", str(script), *args], cwd=repo, env=env, capture_output=True, text=True
    )


def pr(number, branch, *paths):
    return {"number": number, "headRefName": branch, "files": [{"path": p} for p in paths]}


# ---- the gate ---------------------------------------------------------------

class TestGate:
    def test_src_change_without_fragment_is_refused(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 1, r.stdout + r.stderr
        assert "changelog.d" in r.stderr

    def test_src_change_with_a_fresh_fragment_passes_without_touching_cargo(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-thing.md", "## v0.0.171 - 2026-10-25\n\n- thing\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 0, r.stdout + r.stderr
        assert git(repo, "diff", "origin/develop", "--", "Cargo.toml") == ""

    def test_fragment_must_be_above_the_base_maximum(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.170-late.md", "## v0.0.170 - 2026-10-25\n\n- late\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 1
        assert "0.0.170" in r.stderr

    def test_base_maximum_counts_fragments_already_on_develop(self, repo, fake_gh):
        env, _ = fake_gh
        git(repo, "checkout", "-q", "develop")
        write(repo, "changelog.d/v0.0.171-merged.md", "## v0.0.171 - 2026-10-25\n\n- merged\n")
        commit(repo, "merged fragment")
        git(repo, "update-ref", "refs/remotes/origin/develop", "HEAD")
        git(repo, "checkout", "-q", "-b", "feat/y")
        write(repo, "src/a.rs", "fn a() { 2; }\n")
        write(repo, "changelog.d/v0.0.171-dup.md", "## v0.0.171 - 2026-10-25\n\n- dup\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 1, r.stdout + r.stderr

    def test_heading_must_match_file_name(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-thing.md", "## v0.0.172 - 2026-10-25\n\n- thing\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 1
        assert "v0.0.172" in r.stderr

    def test_badly_named_fragment_is_refused(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/0.0.171 Thing.md", "## v0.0.171 - 2026-10-25\n\n- thing\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 1

    def test_number_taken_by_another_open_pr_is_refused(self, repo, fake_gh):
        env, set_prs = fake_gh
        set_prs([pr(400, "feat/other", "src/b.rs", "changelog.d/v0.0.171-other.md")])
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-thing.md", "## v0.0.171 - 2026-10-25\n\n- thing\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 1
        assert "#400" in r.stderr

    def test_ancestor_fragment_in_a_stacked_pr_is_not_a_collision(self, repo, fake_gh):
        """A stacked PR's diff against develop carries its ancestor's
        fragment too. Same path = same entry, not a collision."""
        env, set_prs = fake_gh
        set_prs([
            pr(400, "feat/a", "changelog.d/v0.0.171-a.md"),
            pr(401, "feat/x", "changelog.d/v0.0.171-a.md", "changelog.d/v0.0.172-x.md"),
        ])
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-a.md", "## v0.0.171 - 2026-10-25\n\n- a\n")
        commit(repo, "a")
        write(repo, "changelog.d/v0.0.172-x.md", "## v0.0.172 - 2026-10-25\n\n- x\n")
        commit(repo, "x")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 0, r.stdout + r.stderr

    def test_own_pr_is_excluded_by_branch_name(self, repo, fake_gh):
        env, set_prs = fake_gh
        set_prs([pr(401, "feat/x", "changelog.d/v0.0.171-x-old-name.md")])
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-x.md", "## v0.0.171 - 2026-10-25\n\n- x\n")
        commit(repo, "x")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 0, r.stdout + r.stderr

    def test_ci_head_ref_names_the_own_pr(self, repo, fake_gh):
        """CI checks out a detached merge commit; GITHUB_HEAD_REF is the branch."""
        env, set_prs = fake_gh
        set_prs([pr(401, "feat/x", "changelog.d/v0.0.171-x-old-name.md")])
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-x.md", "## v0.0.171 - 2026-10-25\n\n- x\n")
        commit(repo, "x")
        git(repo, "checkout", "-q", "--detach")
        env = dict(env, GITHUB_HEAD_REF="feat/x")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 0, r.stdout + r.stderr

    def test_gh_unavailable_degrades_loudly_not_silently(self, repo, fake_gh):
        env, _ = fake_gh
        env = dict(env, FAKE_GH_FAIL="1")
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        write(repo, "changelog.d/v0.0.171-thing.md", "## v0.0.171 - 2026-10-25\n\n- thing\n")
        commit(repo, "change")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 0
        assert "OPEN PR" in (r.stdout + r.stderr)

    def test_docs_only_change_needs_nothing(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "docs/x.md", "x\n")
        commit(repo, "docs")
        r = run(GATE, repo, env, "origin/develop")
        assert r.returncode == 0

    def test_skip_hatch_still_works(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "src/a.rs", "fn a() { 1; }\n")
        commit(repo, "change")
        r = run(GATE, repo, dict(env, KAGE_SKIP_CHANGELOG="1"), "origin/develop")
        assert r.returncode == 0


# ---- next_version.sh --------------------------------------------------------

class TestNextVersion:
    def test_next_after_develop(self, repo, fake_gh):
        env, _ = fake_gh
        r = run(NEXT, repo, env)
        assert r.returncode == 0, r.stderr
        assert r.stdout.strip() == "0.0.171"

    def test_skips_numbers_held_by_open_prs(self, repo, fake_gh):
        env, set_prs = fake_gh
        set_prs([
            pr(400, "feat/a", "changelog.d/v0.0.171-a.md"),
            pr(401, "feat/b", "changelog.d/v0.0.171-a.md", "changelog.d/v0.0.174-b.md"),
        ])
        r = run(NEXT, repo, env)
        assert r.stdout.strip() == "0.0.175"

    def test_counts_fragments_already_on_develop(self, repo, fake_gh):
        env, _ = fake_gh
        git(repo, "checkout", "-q", "develop")
        write(repo, "changelog.d/v0.0.180-merged.md", "## v0.0.180 - 2026-10-25\n\n- m\n")
        commit(repo, "m")
        git(repo, "update-ref", "refs/remotes/origin/develop", "HEAD")
        r = run(NEXT, repo, env)
        assert r.stdout.strip() == "0.0.181"

    def test_counts_own_unpushed_fragment(self, repo, fake_gh):
        env, _ = fake_gh
        write(repo, "changelog.d/v0.0.171-mine.md", "## v0.0.171 - 2026-10-25\n\n- mine\n")
        r = run(NEXT, repo, env)
        assert r.stdout.strip() == "0.0.172"

    def test_new_writes_a_fragment_with_matching_heading(self, repo, fake_gh):
        env, _ = fake_gh
        r = run(NEXT, repo, env, "--new", "my-change")
        assert r.returncode == 0, r.stderr
        path = repo / "changelog.d" / "v0.0.171-my-change.md"
        assert path.exists(), r.stdout
        assert path.read_text(encoding="utf-8").startswith("## v0.0.171 - ")

    def test_gh_failure_warns(self, repo, fake_gh):
        env, _ = fake_gh
        r = run(NEXT, repo, dict(env, FAKE_GH_FAIL="1"))
        assert r.stdout.strip() == "0.0.171"
        assert "OPEN PR" in r.stderr


# ---- pr_conflicts.sh --------------------------------------------------------

class TestPrConflicts:
    def test_reports_the_colliding_file_in_merge_order(self, repo, fake_gh):
        env, _ = fake_gh
        # three branches off develop: a and b both edit src/a.rs; c is independent
        for name, rel, text in [
            ("feat/a", "src/a.rs", "fn a() { 'a'; }\n"),
            ("feat/b", "src/a.rs", "fn a() { 'b'; }\n"),
            ("feat/c", "src/c.rs", "fn c() {}\n"),
        ]:
            git(repo, "checkout", "-q", "-B", name, "origin/develop")
            write(repo, rel, text)
            commit(repo, name)
        git(repo, "checkout", "-q", "develop")
        before = git(repo, "for-each-ref")
        r = run(CONFLICTS, repo, env, "feat/a", "feat/b", "feat/c")
        assert r.returncode == 1, r.stdout + r.stderr
        lines = r.stdout.splitlines()
        a = next(l for l in lines if "feat/a" in l)
        b = next(l for l in lines if "feat/b" in l)
        c = next(l for l in lines if "feat/c" in l)
        assert "✅" in a and "✅" in c
        assert "❌" in b and "src/a.rs" in b
        assert git(repo, "for-each-ref") == before, "a dry run must not move any ref"

    def test_two_fragments_never_collide(self, repo, fake_gh):
        env, _ = fake_gh
        for name in ("feat/a", "feat/b"):
            git(repo, "checkout", "-q", "-B", name, "origin/develop")
            write(repo, f"changelog.d/v0.0.17{1 if name.endswith('a') else 2}-{name[-1]}.md", "## v\n")
            commit(repo, name)
        r = run(CONFLICTS, repo, env, "feat/a", "feat/b")
        assert r.returncode == 0, r.stdout + r.stderr


# ---- call sites -------------------------------------------------------------

class TestCallSites:
    def test_ci_gate_can_see_open_prs(self):
        """The duplicate-number check calls `gh pr list`; without a token in
        the CI step it silently degrades to a warning on every PR."""
        content = CI.read_text(encoding="utf-8")
        gate_job = content.split("version-gate:", 1)[1].split("\n  test:", 1)[0]
        assert "GH_TOKEN" in gate_job

    def test_gate_and_next_version_share_one_version_reader(self):
        for script in (GATE, NEXT):
            content = script.read_text(encoding="utf-8")
            code = "\n".join(l for l in content.splitlines() if not l.lstrip().startswith("#"))
            assert "lib/versions.sh" in code, f"{script.name} must source the shared reader"
            assert "max_version_at_ref" in code, f"{script.name} must use the shared max"
