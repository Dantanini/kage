"""Tests for scripts/privacy_gate.py and its call site in scripts/pr.sh.

All data is invented and hermetic: every test builds its own data dir and git
repo; the real data dir is never read.
"""

import importlib.util
import os
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
GATE = ROOT / "scripts" / "privacy_gate.py"
PR_SCRIPT = ROOT / "scripts" / "pr.sh"

NAME = "Momo"
NAME2 = "測試成員甲"
ACCOUNT = "900000001"


def _load_gate():
    spec = importlib.util.spec_from_file_location("privacy_gate", GATE)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _git(repo, *args):
    subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid",
         "-c", "commit.gpgsign=false", *args],
        cwd=repo, check=True, capture_output=True, text=True,
    )


def make_data_dir(tmp_path, config=True, terms=None):
    d = tmp_path / "data"
    d.mkdir()
    if config:
        (d / "config.yaml").write_text(
            "members:\n"
            "  a:\n"
            f"    display_name: {NAME}\n    chat_id: {ACCOUNT}\n"
            "  b:\n"
            f"    display_name: \"{NAME2}\"\n    user_id: -900000002\n"
            "    chat_id: 12345\n",
            encoding="utf-8",
        )
    if terms is not None:
        (d / "privacy-terms.txt").write_text(terms, encoding="utf-8")
    return d


def make_repo(tmp_path, base_files, feature_files=None, message="feat: change",
              removed=()):
    """Repo with refs/remotes/origin/develop = base and HEAD = feature commit."""
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    for name, text in base_files.items():
        (repo / name).write_text(text, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "-m", "base")
    _git(repo, "update-ref", "refs/remotes/origin/develop", "HEAD")
    for name, text in (feature_files or {}).items():
        (repo / name).write_text(text, encoding="utf-8")
    for name in removed:
        (repo / name).unlink()
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "--allow-empty", "-m", message)
    return repo


def run_gate(repo, data_dir, *gate_args):
    return subprocess.run(
        ["python3", str(GATE), "--base", "origin/develop", "--repo", str(repo),
         "--data-dir", str(data_dir), *gate_args],
        capture_output=True, text=True,
    )


# 1 ---------------------------------------------------------------- names
class TestNames:
    def test_added_line_with_member_name_is_refused(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": f"one\nhello {NAME}\n"})
        r = run_gate(repo, make_data_dir(tmp_path))
        assert r.returncode == 2

    def test_non_ascii_name_matches_as_substring(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": f"one\n前綴{NAME2}後綴\n"})
        assert run_gate(repo, make_data_dir(tmp_path)).returncode == 2

    def test_name_only_on_removed_line_is_clean(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": f"keep\n{NAME}\n"},
                         {"a.txt": "keep\n"})
        assert run_gate(repo, make_data_dir(tmp_path)).returncode == 0

    def test_name_only_in_context_is_clean(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": f"{NAME}\nx\n"},
                         {"a.txt": f"{NAME}\nx\ny\n"})
        assert run_gate(repo, make_data_dir(tmp_path)).returncode == 0


# 2 ------------------------------------------------------------ account ids
class TestAccountIds:
    def test_added_account_id_is_refused(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": f"one\nid = {ACCOUNT}\n"})
        assert run_gate(repo, make_data_dir(tmp_path)).returncode == 2

    def test_negative_user_id_matches_on_digits(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": "one\nid = 900000002\n"})
        assert run_gate(repo, make_data_dir(tmp_path)).returncode == 2

    def test_id_inside_longer_digit_string_is_clean(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": f"one\nx = 1{ACCOUNT}\ny = {ACCOUNT}7\n"})
        assert run_gate(repo, make_data_dir(tmp_path)).returncode == 0

    def test_short_ids_are_not_terms(self):
        gate = _load_gate()
        # 12345 has fewer than 9 digits: never loaded as an account id
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            Path(d, "config.yaml").write_text("chat_id: 12345\nuser_id: 900000003\n")
            terms = gate.load_terms(d)
        kinds = {(t.kind, t.text) for t in terms}
        assert ("account id", "900000003") in kinds
        assert ("account id", "12345") not in kinds


class TestConfigIdLayouts:
    """Ids are found whatever YAML layout the config uses."""

    def _ids(self, text):
        return _load_gate().config_ids(text)

    def test_inline_mapping_with_several_keys_on_one_line(self):
        text = "roles: { owner: { chat_id: 900000003 }, partner: { user_id: -900000004 } }\n"
        assert self._ids(text) == {"900000003", "900000004"}

    def test_quoted_key_and_value(self):
        assert self._ids('"chat_id": "900000010"\n') == {"900000010"}

    def test_inline_list_under_a_plural_key(self):
        assert self._ids("allowed_user_ids: [900000005, 900000006]\n") == {"900000005", "900000006"}

    def test_block_list_under_a_plural_key_stops_at_the_next_key(self):
        text = "chat_ids:\n  - 900000007\n\n  - 900000008\nlimits:\n  - 900000009\n"
        assert self._ids(text) == {"900000007", "900000008"}

    def test_numbers_under_other_keys_are_not_ids(self):
        assert self._ids("max_bytes: 1073741824\nthread_id: 900000011\n") == set()

    def test_comment_is_ignored(self):
        assert self._ids("# chat_id: 900000012\n") == set()

    def test_id_from_inline_mapping_is_refused_in_added_lines(self, tmp_path):
        data = tmp_path / "data"
        data.mkdir()
        (data / "config.yaml").write_text(
            "roles: { owner: { chat_id: 900000003 } }\n", encoding="utf-8")
        repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "one\nid 900000003\n"})
        r = run_gate(repo, data)
        assert r.returncode == 2
        assert "account id" in r.stderr


# 3 ----------------------------------------------------------- listed terms
class TestListedTerms:
    def test_listed_term_is_refused(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": "one\nvisit Sunrise Clinic\n"})
        data = make_data_dir(tmp_path, config=False, terms="Sunrise Clinic\n")
        assert run_gate(repo, data).returncode == 2

    def test_comments_blanks_and_one_char_terms_ignored(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": "one\n# x\nzzz q\n"})
        data = make_data_dir(tmp_path, config=False,
                             terms="# zzz\n\n   \nq\n#q\n")
        r = run_gate(repo, data)
        assert r.returncode == 0
        assert "skipped" in r.stderr  # nothing usable was loaded

    def test_load_terms_filters(self, tmp_path):
        gate = _load_gate()
        data = make_data_dir(tmp_path, config=False,
                             terms="# comment\n\nq\nclinicname\n")
        assert [t.text for t in gate.load_terms(str(data))] == ["clinicname"]


# 4 -------------------------------------------------------- matching rules
class TestMatching:
    def test_ascii_term_whole_word_case_insensitive(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": "one\nmet ANN today\n"})
        data = make_data_dir(tmp_path, config=False, terms="ann\n")
        assert run_gate(repo, data).returncode == 2

    def test_ascii_term_not_inside_longer_identifier(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"},
                         {"a.txt": "one\nannotation ann_x xann ann9\n"})
        data = make_data_dir(tmp_path, config=False, terms="ann\n")
        assert run_gate(repo, data).returncode == 0

    def test_ascii_term_adjacent_to_punctuation_matches(self):
        gate = _load_gate()
        m = gate.compile_matchers([gate.Term("listed term", "ann")])
        assert gate.find_hits("(Ann)", m) == ["listed term"]
        assert gate.find_hits("annotation", m) == []


# 5 ----------------------------------------------------------- commit msgs
def test_commit_message_with_term_is_refused(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "two\n"},
                     message="fix: handle Sunrise Clinic case")
    data = make_data_dir(tmp_path, config=False, terms="Sunrise Clinic\n")
    r = run_gate(repo, data)
    assert r.returncode == 2
    assert "commit " in r.stderr


# 6 ------------------------------------------------------ caller PR text
class TestCallerText:
    def _setup(self, tmp_path):
        repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "two\n"})
        data = make_data_dir(tmp_path, config=False, terms="Sunrise Clinic\n")
        return repo, data

    @pytest.mark.parametrize("args", [
        ["--body", "notes about Sunrise Clinic"],
        ["-b", "notes about Sunrise Clinic"],
        ["--body=notes about Sunrise Clinic"],
        ["--title", "about Sunrise Clinic"],
        ["-t", "about Sunrise Clinic"],
        ["--title=about Sunrise Clinic"],
    ])
    def test_inline_title_and_body_refused(self, tmp_path, args):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", *args)
        assert r.returncode == 2
        assert "PR title" in r.stderr or "PR body" in r.stderr

    @pytest.mark.parametrize("flag", ["--body-file", "-F"])
    def test_body_file_refused(self, tmp_path, flag):
        repo, data = self._setup(tmp_path)
        f = tmp_path / "body.md"
        f.write_text("text Sunrise Clinic text", encoding="utf-8")
        r = run_gate(repo, data, "--", flag, str(f))
        assert r.returncode == 2
        assert "PR body" in r.stderr

    def test_clean_caller_text_passes(self, tmp_path):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", "--title", "fine", "--body", "fine too")
        assert r.returncode == 0

    @pytest.mark.parametrize("args", [
        ["--body-file", "-"], ["-F", "-"], ["--body-file=-"], ["-F-"], ["-F=-"],
    ])
    def test_stdin_body_is_refused_because_it_cannot_be_checked(self, tmp_path, args):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", *args)
        assert r.returncode == 2
        assert "PR body" in r.stderr

    def test_unreadable_body_file_is_refused(self, tmp_path):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", "--body-file", str(tmp_path / "missing.md"))
        assert r.returncode == 2
        assert "PR body" in r.stderr

    @pytest.mark.parametrize("args", [
        ["-bnotes about Sunrise Clinic"],
        ["-b=notes about Sunrise Clinic"],
        ["-tabout Sunrise Clinic"],
        ["-dt", "about Sunrise Clinic"],
        ["-dbnotes about Sunrise Clinic"],
    ])
    def test_attached_and_clustered_short_flags_refused(self, tmp_path, args):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", *args)
        assert r.returncode == 2
        assert "PR title" in r.stderr or "PR body" in r.stderr

    def test_values_of_other_flags_are_not_read_as_title_or_body(self, tmp_path):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", "--label", "Sunrise Clinic", "-a", "Sunrise Clinic",
                     "--title", "fine")
        assert r.returncode == 0, r.stderr

    def test_body_tripping_scan_for_sensitive_is_refused(self, tmp_path):
        repo, data = self._setup(tmp_path)
        r = run_gate(repo, data, "--", "--body", "see profile/ notes")
        assert r.returncode == 2
        assert "personal_dirs" in r.stderr

    def test_body_file_equals_form_refused(self, tmp_path):
        repo, data = self._setup(tmp_path)
        f = tmp_path / "body.md"
        f.write_text("text Sunrise Clinic text", encoding="utf-8")
        r = run_gate(repo, data, "--", "--body", "clean", f"--body-file={f}")
        assert r.returncode == 2
        assert "PR body" in r.stderr

    def test_parse_gh_args(self, tmp_path):
        gate = _load_gate()
        f = tmp_path / "b.md"
        f.write_text("from file")
        title, body, problems = gate.parse_gh_args(["--base", "develop", "-t", "T", "-F", str(f)])
        assert (title, body, problems) == ("T", "from file", [])
        assert gate.parse_gh_args(["--title=A", "--body=B"]) == ("A", "B", [])
        assert gate.parse_gh_args([]) == (None, None, [])
        assert len(gate.parse_gh_args(["-F", "-"])[2]) == 1


# 7 --------------------------------------------------------- degraded cases
def test_no_term_list_skips_with_warning(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": f"one\n{NAME}\n"})
    empty = tmp_path / "empty"
    empty.mkdir()
    r = run_gate(repo, empty)
    assert r.returncode == 0
    assert "no term list found" in r.stderr and "skipped" in r.stderr


def test_unresolvable_base_still_scans_caller_text(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "two\n"})
    data = make_data_dir(tmp_path, config=False, terms="Sunrise Clinic\n")
    r = subprocess.run(
        ["python3", str(GATE), "--base", "origin/nope", "--repo", str(repo),
         "--data-dir", str(data), "--", "--body", "Sunrise Clinic"],
        capture_output=True, text=True,
    )
    assert r.returncode == 2
    assert "origin/nope" in r.stderr  # warning names the base


def test_data_dir_falls_back_to_env(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": f"one\n{NAME}\n"})
    data = make_data_dir(tmp_path)
    r = subprocess.run(
        ["python3", str(GATE), "--base", "origin/develop", "--repo", str(repo)],
        capture_output=True, text=True,
        env={**os.environ, "KAGE_V3_DATA_DIR": str(data)},
    )
    assert r.returncode == 2


# 8 -------------------------------------------------------- output hygiene
def test_matched_text_never_printed_and_location_is_correct(tmp_path):
    base = "l1\nl2\nl3\n"
    feature = f"l1\nl2\nl3\nl4\nsecret {NAME} here\n"
    repo = make_repo(tmp_path, {"a.txt": base}, {"a.txt": feature},
                     message=f"note {ACCOUNT}")
    r = run_gate(repo, make_data_dir(tmp_path), "--", "--title", f"{NAME2} t")
    assert r.returncode == 2
    out = r.stdout + r.stderr
    for secret in (NAME, NAME2, ACCOUNT):
        assert secret not in out
    assert "a.txt:5: member name" in r.stderr
    assert "PR title: member name" in r.stderr
    assert "account id" in r.stderr


def test_added_line_starting_with_plus_plus_does_not_hide_later_lines(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"},
                     {"a.txt": f"one\nsafe\n++ heading\n{NAME}\n"})
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "a.txt:4: member name" in r.stderr


def _commit(repo, files, message, removed=()):
    for name, text in files.items():
        (repo / name).write_text(text, encoding="utf-8")
    for name in removed:
        (repo / name).unlink()
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "--allow-empty", "-m", message)


def _advance_base(repo, files, message):
    """Move origin/develop forward by one commit, then return to the branch."""
    _git(repo, "checkout", "-q", "-b", "basework", "refs/remotes/origin/develop")
    _commit(repo, files, message)
    _git(repo, "update-ref", "refs/remotes/origin/develop", "HEAD")
    _git(repo, "checkout", "-q", "main")


def test_term_added_then_deleted_in_a_later_commit_is_refused(tmp_path):
    # The final diff is clean, but the first commit would still be pushed.
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"notes.txt": f"about {NAME}\n"},
                     message="feat: add notes")
    _commit(repo, {}, "chore: drop notes", removed=("notes.txt",))
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "notes.txt:1: member name" in r.stderr
    assert "commit " in r.stderr


def test_lines_merged_in_from_base_are_not_blamed_on_the_branch(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"b.txt": "clean\n"})
    _advance_base(repo, {"c.txt": f"legacy {NAME}\n"}, "base: legacy")
    _git(repo, "merge", "-q", "--no-ff", "--no-edit", "refs/remotes/origin/develop")
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 0, r.stderr


def test_term_only_in_a_merge_resolution_is_refused(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "feature side\n"})
    _advance_base(repo, {"a.txt": "base side\n"}, "base: change")
    merge = subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid",
         "merge", "--no-edit", "refs/remotes/origin/develop"],
        cwd=repo, capture_output=True, text=True,
    )
    assert merge.returncode != 0  # the two sides conflict
    (repo / "a.txt").write_text(f"resolved by {NAME}\n", encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "--no-edit")
    _commit(repo, {"a.txt": "resolved\n"}, "fix: tidy")
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "member name" in r.stderr


def test_file_with_a_git_quoted_name_is_still_scanned(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {'we"ird.txt': f"about {NAME}\n"})
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "member name" in r.stderr


def test_file_name_containing_a_term_is_refused_without_echoing_it(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {f"{NAME}-notes.txt": "clean\n"})
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "file name" in r.stderr
    assert NAME not in r.stdout + r.stderr


def test_path_with_a_term_is_withheld_from_line_locations(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"},
                     {f"{NAME}-notes.txt": f"line about {ACCOUNT}\n"})
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "account id" in r.stderr
    assert NAME not in r.stdout + r.stderr


def test_branch_name_containing_a_term_is_refused(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "two\n"})
    _git(repo, "checkout", "-q", "-b", f"feat/{NAME.lower()}-fix")
    r = run_gate(repo, make_data_dir(tmp_path))
    assert r.returncode == 2
    assert "branch name" in r.stderr
    assert NAME.lower() not in (r.stdout + r.stderr).lower()


def test_parse_diff_tracks_new_line_numbers():
    gate = _load_gate()
    diff = (
        "diff --git a/f.py b/f.py\n--- a/f.py\n+++ b/f.py\n"
        "@@ -1,0 +2,2 @@\n+x\n+y\n"
        "@@ -10,1 +12,0 @@\n-gone\n"
        "@@ -20,0 +30 @@\n+z\n"
    )
    assert gate.parse_diff(diff) == [("f.py", 2, "x"), ("f.py", 3, "y"), ("f.py", 30, "z")]


# 9 ------------------------------------------------------------- call site
class TestCallSite:
    def _code(self):
        return "\n".join(
            l for l in PR_SCRIPT.read_text(encoding="utf-8").splitlines()
            if not l.lstrip().startswith("#")
        )

    def test_gate_runs_before_push_and_pr_create(self):
        code = self._code()
        gate = code.find("privacy_" + "gate.py")
        push = code.find("git " + "push")
        create = code.find("gh pr " + "create")
        bump = code.find("check_version_" + "bump.sh")
        dry = code.find("DRY_RUN\" = " + "true")
        assert gate != -1, "pr.sh no longer invokes the privacy gate"
        assert bump < gate < push and gate < create
        assert gate < dry, "gate must run before the --dry-run exit"
        assert gate < code.find("pr_" + "body.py")

    def test_gate_failure_aborts_with_exit_2(self):
        code = self._code()
        i = code.find("privacy_" + "gate.py")
        tail = code[i:i + 600]
        assert "exit 2" in tail

    def _dry_run(self, tmp_path, feature_text, terms):
        repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": feature_text})
        data = make_data_dir(tmp_path, config=False, terms=terms)
        return subprocess.run(
            ["bash", str(PR_SCRIPT), "--dry-run", "--branch", "feat/x"],
            cwd=repo, capture_output=True, text=True,
            env={**os.environ, "KAGE_V3_DATA_DIR": str(data),
                 "KAGE_SKIP_CHANGELOG": "1"},
        )

    def test_dry_run_refuses_branch_with_listed_term(self, tmp_path):
        r = self._dry_run(tmp_path, "one\nSunrise Clinic\n", "Sunrise Clinic\n")
        assert r.returncode == 2, r.stdout + r.stderr
        assert "Sunrise Clinic" not in r.stdout + r.stderr

    def test_dry_run_passes_clean_branch(self, tmp_path):
        r = self._dry_run(tmp_path, "one\ntwo\n", "Sunrise Clinic\n")
        assert r.returncode == 0, r.stdout + r.stderr

    def test_dry_run_checks_the_branch_name_it_was_told_to_push(self, tmp_path):
        # The checked-out branch is clean; only the name handed to pr.sh is not.
        repo = make_repo(tmp_path, {"a.txt": "one\n"}, {"a.txt": "one\ntwo\n"})
        data = make_data_dir(tmp_path, config=False, terms="Sunrise\n")
        r = subprocess.run(
            ["bash", str(PR_SCRIPT), "--dry-run", "--branch", "feat/sunrise-fix"],
            cwd=repo, capture_output=True, text=True,
            env={**os.environ, "KAGE_V3_DATA_DIR": str(data),
                 "KAGE_SKIP_CHANGELOG": "1"},
        )
        assert r.returncode == 2, r.stdout + r.stderr


def test_strict_pr_scan_refuses_a_partial_policy(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "a"}, {"a.txt": "b"})
    data = make_data_dir(tmp_path, config=False, terms="Sample Marker")
    result = subprocess.run(["python3", str(GATE), "--require-scan", "--repo", str(repo),
                             "--data-dir", str(data)], capture_output=True)
    assert result.returncode == 2 and b"external identifiers" in result.stderr


def test_strict_pr_scan_requires_common_base(tmp_path):
    repo = make_repo(tmp_path, {"a.txt": "a"}, {"a.txt": "b"})
    data = make_data_dir(tmp_path, terms="Sample Marker")
    cmd = ["python3", str(GATE), "--require-scan", "--repo", str(repo), "--data-dir", str(data)]
    assert subprocess.run(cmd, capture_output=True).returncode == 0
    assert subprocess.run(cmd + ["--base", "missing/base"], capture_output=True).returncode == 2


def test_dry_run_in_source_export_needs_no_remote(tmp_path):
    data = make_data_dir(tmp_path, terms="Sample Marker")
    result = subprocess.run(["bash", str(PR_SCRIPT), "--dry-run", "--branch", "feat/sample"],
                            cwd=tmp_path, env={**os.environ, "GIT_CEILING_DIRECTORIES": str(tmp_path.parent),
                                              "GIT_ALLOW_PROTOCOL": "", "KAGE_V3_DATA_DIR": str(data)},
                            capture_output=True)
    assert result.returncode == 0 and b"--base develop" in result.stdout

def test_bot_url_is_blocked_in_code_and_never_echoed(tmp_path):
    for index, sep in enumerate((":", "%3A")):
        sub = tmp_path / str(index)
        sub.mkdir()
        token = "9" * 10 + sep + "T" * 35
        repo = make_repo(sub, {"a.txt": "a"}, {"a.txt": "/bot" + token + "/sendMessage"})
        data = make_data_dir(sub, terms="Sample Marker")
        r = run_gate(repo, data)
        assert r.returncode == 2 and "telegram_bot_token" in r.stderr
        assert token not in r.stderr + r.stdout
