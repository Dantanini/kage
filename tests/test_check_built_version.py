"""scripts/check_built_version.sh — does the release build carry *this* checkout's version?

2026-10-25 18:55: /deploy shipped a binary reporting v0.0.178 while develop
only reached v0.0.177. The v0.0.178 fragment lived only in a still-open PR's
worktree; that worktree had run `cargo check --release` against the shared
target dir at 18:32, and cargo — keying build-script freshness on file mtimes
relative to whichever checkout is building — never re-ran build.rs for the
deploy. The deploy then printed nothing about versions, so nobody saw it.

This script reads what build.rs actually emitted (target/release/build/kage-*/
output) and compares it to the checkout being deployed: same root, same
highest changelog entry. Mismatch = exit 1, before the restart.
"""

import os
import shutil
import stat
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).parent.parent
SCRIPT = ROOT / "scripts" / "check_built_version.sh"


@pytest.fixture
def repo(tmp_path):
    r = tmp_path / "repo"
    (r / "scripts" / "lib").mkdir(parents=True)
    shutil.copy(SCRIPT, r / "scripts" / "check_built_version.sh")
    shutil.copy(ROOT / "scripts" / "lib" / "versions.sh", r / "scripts" / "lib" / "versions.sh")
    (r / "CHANGELOG.md").write_text("# Changelog\n\n## v0.0.170 - 2026-10-24\n\n- x\n")
    (r / "changelog.d").mkdir()
    (r / "changelog.d" / "v0.0.177-a.md").write_text("## v0.0.177 - 2026-10-25\n")
    (r / "changelog.d" / "README.md").write_text("not a fragment\n")
    (r / "Cargo.toml").write_text('[package]\nname = "kage"\nversion = "0.0.160"\n')
    return r


def emit(target, name, version, root, mtime=None, new_syntax=False):
    d = target / "release" / "build" / name
    d.mkdir(parents=True, exist_ok=True)
    p = "cargo::" if new_syntax else "cargo:"
    f = d / "output"
    f.write_text(
        f"{p}rerun-if-changed=CHANGELOG.md\n"
        f"{p}rustc-env=KAGE_VERSION={version}\n"
        f"{p}rustc-env=KAGE_VERSION_ROOT={root}\n"
    )
    if mtime is not None:
        os.utime(f, (mtime, mtime))
    return f


def run(repo, target):
    return subprocess.run(
        ["bash", str(repo / "scripts" / "check_built_version.sh"), str(target)],
        cwd=repo,
        capture_output=True,
        text=True,
    )


def test_matching_build_passes_and_says_both_numbers(repo, tmp_path):
    target = repo / "target"
    emit(target, "kage-aaa", "0.0.177", repo)
    p = run(repo, target)
    assert p.returncode == 0, p.stdout + p.stderr
    assert "KAGE_VERSION=0.0.177" in p.stdout
    assert "0.0.177" in p.stdout.split("changelog")[-1], "要印出 changelog 最大值給 deploy.log 對照"


def test_new_cargo_syntax_is_read_too(repo):
    target = repo / "target"
    emit(target, "kage-aaa", "0.0.177", repo, new_syntax=True)
    assert run(repo, target).returncode == 0


def test_version_from_another_checkout_fails(repo, tmp_path):
    """The 10/25 shape: build.rs last ran in a worktree that had v0.0.178."""
    other = tmp_path / "wt"
    other.mkdir()
    target = repo / "target"
    emit(target, "kage-aaa", "0.0.178", other)
    p = run(repo, target)
    assert p.returncode == 1
    assert "0.0.178" in p.stdout + p.stderr and "0.0.177" in p.stdout + p.stderr


def test_same_number_but_other_root_still_fails(repo, tmp_path):
    """Equal by luck is not proof: the numbers matched only because nothing changed yet."""
    other = tmp_path / "wt"
    other.mkdir()
    target = repo / "target"
    emit(target, "kage-aaa", "0.0.177", other)
    p = run(repo, target)
    assert p.returncode == 1
    assert str(other) in p.stdout + p.stderr


def test_root_compare_survives_symlinks(repo, tmp_path):
    link = tmp_path / "link"
    link.symlink_to(repo)
    target = repo / "target"
    emit(target, "kage-aaa", "0.0.177", link)
    assert run(repo, target).returncode == 0


def test_lower_built_version_fails(repo):
    target = repo / "target"
    emit(target, "kage-aaa", "0.0.176", repo)
    assert run(repo, target).returncode == 1


def test_newest_output_wins(repo, tmp_path):
    """Old build dirs linger (feature/profile changes); only the latest run counts."""
    other = tmp_path / "wt"
    other.mkdir()
    target = repo / "target"
    emit(target, "kage-old", "0.0.178", other, mtime=1_000_000)
    emit(target, "kage-new", "0.0.177", repo, mtime=2_000_000)
    assert run(repo, target).returncode == 0
    emit(target, "kage-old", "0.0.178", other, mtime=3_000_000)
    assert run(repo, target).returncode == 1


def test_no_build_output_fails_closed(repo):
    """Deploy just built; finding nothing means we are looking in the wrong place."""
    p = run(repo, repo / "target")
    assert p.returncode == 1
    assert "找不到" in p.stdout + p.stderr


def test_output_without_root_line_fails(repo):
    """A build.rs from before this fix wrote no root — cannot vouch for it."""
    target = repo / "target"
    d = target / "release" / "build" / "kage-aaa"
    d.mkdir(parents=True)
    (d / "output").write_text("cargo:rustc-env=KAGE_VERSION=0.0.177\n")
    assert run(repo, target).returncode == 1
