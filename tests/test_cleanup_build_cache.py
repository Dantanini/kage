"""Destructive checks use disposable fixtures, never the host's real caches."""
import fcntl
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import time

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/cleanup_build_cache.py"
spec = importlib.util.spec_from_file_location("cleanup_build_cache", SCRIPT)
clean = importlib.util.module_from_spec(spec)
spec.loader.exec_module(clean)
TAG = "Signature: 8a477f597d28d172789f06886806bc55\n"
LOCKS = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")


@pytest.fixture
def cache(tmp_path):
    target = tmp_path / "target"
    profile = target / "debug"
    profile.mkdir(parents=True)
    (target / "CACHEDIR.TAG").write_text(TAG)
    for name in LOCKS:
        (profile / name).touch()
    (profile / "incremental").mkdir()
    (profile / "incremental" / "old.o").write_bytes(b"cache" * 1024)
    (target / "release").mkdir()
    (target / "release" / "kage").write_bytes(b"running release")
    return target


def execute(cache, **kwargs):
    # Fixture ctime is also old relative to the injected clock. No host clock
    # changes and no weakening the production seven-day minimum.
    return clean.run_cleanup([cache], now=time.time() + 9 * 86400,
                             probe=kwargs.pop("probe", lambda: (set(), set())), **kwargs)


def test_apply_removes_old_cache_but_keeps_locks_release_and_unknown_files(cache):
    (cache / "debug" / "notes.txt").write_text("not a known generated directory")
    inodes = [(cache / "debug" / n).stat().st_ino for n in LOCKS]
    r = execute(cache, apply=True)
    assert not (cache / "debug/incremental/old.o").exists(), "eligible old cache must be removed"
    assert (cache / "debug/incremental").is_dir(), "the cache directory itself stays"
    assert r["removed_bytes"] > 0
    assert (cache / "release/kage").read_bytes() == b"running release"
    assert (cache / "debug/notes.txt").exists()
    assert [(cache / "debug" / n).stat().st_ino for n in LOCKS] == inodes


def test_default_is_a_dry_run(cache):
    r = execute(cache)
    assert (cache / "debug/incremental/old.o").exists()
    assert r["removed_bytes"] == 0
    assert any(x.get("would_remove") for x in r["entries"])


@pytest.mark.parametrize("lock", LOCKS)
def test_each_cargo_lock_protects_cache(cache, lock):
    with (cache / "debug" / lock).open("r+b") as f:
        fcntl.flock(f, fcntl.LOCK_SH | fcntl.LOCK_NB)
        execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()


def test_recent_nested_file_protects_entire_directory(cache):
    now = time.time() + 9 * 86400
    p = cache / "debug/incremental/old.o"
    os.utime(p, (now, now))
    execute(cache, apply=True)
    assert p.exists()


@pytest.mark.parametrize("reference", ["fd", "cwd", "maps_or_exe"])
def test_process_reference_protects_profile(cache, reference):
    # The probe aggregates cwd/exe/maps/fd paths; none may be ignored.
    execute(cache, apply=True, probe=lambda: ({str(cache / "debug/incremental/old.o")}, set()))
    assert (cache / "debug/incremental/old.o").exists(), reference


def test_inode_reference_catches_a_process_using_another_hardlink(cache):
    st = (cache / "debug/incremental/old.o").stat()
    execute(cache, apply=True, probe=lambda: (set(), {(st.st_dev, st.st_ino)}))
    assert (cache / "debug/incremental/old.o").exists()


def test_unreadable_process_inventory_fails_closed(cache):
    def unknown():
        raise PermissionError("cannot inspect a same-user process")
    execute(cache, apply=True, probe=unknown)
    assert (cache / "debug/incremental/old.o").exists()


def test_unknown_or_missing_cache_tag_and_missing_lock_are_preserved(cache):
    (cache / "CACHEDIR.TAG").write_text("ordinary personal folder")
    execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()
    (cache / "CACHEDIR.TAG").write_text(TAG)
    (cache / "debug/.cargo-build-lock").unlink()
    execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()


def test_symlink_nested_inside_an_entry_preserves_that_entry(cache, tmp_path):
    secret = tmp_path / "memory.txt"
    secret.write_text("irreplaceable")
    (cache / "debug/incremental/crate").mkdir()
    (cache / "debug/incremental/crate/old.bin").write_bytes(b"c")
    (cache / "debug/incremental/crate/escape").symlink_to(secret)
    execute(cache, apply=True)
    assert (cache / "debug/incremental/crate/old.bin").exists()
    assert secret.read_text() == "irreplaceable"


def test_symlinked_parent_is_not_followed(cache, tmp_path):
    alias = tmp_path / "alias"
    alias.symlink_to(cache.parent, target_is_directory=True)
    execute(alias / "target", apply=True)
    assert (cache / "debug/incremental/old.o").exists()


def test_special_file_is_not_deleted(cache):
    os.mkfifo(cache / "debug/incremental/pipe")
    execute(cache, apply=True)
    assert (cache / "debug/incremental/pipe").exists()


def test_second_process_probe_catches_a_new_reader(cache):
    calls = iter([(set(), set()), ({str(cache / "debug/incremental/old.o")}, set())])
    execute(cache, apply=True, probe=lambda: next(calls))
    assert (cache / "debug/incremental/old.o").exists()


def test_discovery_keeps_claude_and_source_directories_outside_cleanup(tmp_path):
    tmp = tmp_path / "tmp"
    tmp.mkdir()
    (tmp / "claude-1000").mkdir()
    work = tmp / "kage-feature-20261019"
    work.mkdir()
    (work / "Cargo.toml").write_text('[package]\nname="kage"')
    (work / "target").mkdir()
    (work / "target/CACHEDIR.TAG").write_text(TAG)
    (work / "memory.txt").write_text("keep source/notes")
    (tmp / "kage-ordinary-file").write_text("keep")
    targets = clean.discover_targets(tmp_root=tmp)
    assert targets == [work / "target"]
    execute(work / "target", apply=True)
    assert (work / "memory.txt").read_text() == "keep source/notes"


def test_world_writable_directory_is_preserved(cache):
    os.chmod(cache / "debug/incremental", 0o777)
    execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()


def test_unknown_filesystem_and_large_inventory_are_preserved(cache, monkeypatch):
    def unknown(_):
        raise clean.Preserve("unknown fs")
    monkeypatch.setattr(clean, "local_filesystem", unknown)
    execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()
    monkeypatch.undo()
    monkeypatch.setattr(clean, "MAX_ENTRIES", 1)
    execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()


@pytest.mark.parametrize("source", ["fd", "cwd", "exe", "maps"])
def test_proc_inventory_reads_actual_reference_sources(cache, tmp_path, source):
    proc_root = tmp_path / "proc"
    proc = proc_root / "99999999"
    (proc / "fd").mkdir(parents=True)
    (proc / "cwd").symlink_to("/", target_is_directory=True)
    (proc / "exe").symlink_to("/bin/false")
    (proc / "maps").write_text("")
    p = cache / "debug/incremental/old.o"
    if source == "maps":
        st = p.stat()
        (proc / "maps").write_text(
            f"1000-2000 r--p 00000000 {os.major(st.st_dev):x}:{os.minor(st.st_dev):x} {st.st_ino} {p}\n")
    else:
        dest = proc / "fd/5" if source == "fd" else proc / source
        if dest.is_symlink():
            dest.unlink()
        dest.symlink_to(p)
    execute(cache, apply=True, probe=lambda: clean.process_references(proc_root))
    assert p.exists(), f"live {source} reference must preserve cached data"


# --- Per-entry reaping: one fresh entry must not pin a whole cache directory.

def _age(path, when):
    for p in [path, *path.rglob("*")] if path.is_dir() else [path]:
        os.utime(p, (when, when), follow_symlinks=False)


def test_old_entries_are_removed_while_fresh_siblings_stay(cache):
    now = time.time() + 9 * 86400
    inc = cache / "debug/incremental"
    (inc / "crate-old").mkdir()
    (inc / "crate-old/s-1.bin").write_bytes(b"x" * 4096)
    (inc / "crate-new").mkdir()
    (inc / "crate-new/s-2.bin").write_bytes(b"y" * 4096)
    _age(inc / "crate-new", now)
    deps = cache / "debug/deps"
    deps.mkdir()
    (deps / "libold-1.rlib").write_bytes(b"o" * 4096)
    (deps / "libnew-2.rlib").write_bytes(b"n" * 4096)
    _age(deps / "libnew-2.rlib", now)
    r = execute(cache, apply=True)
    assert not (inc / "crate-old").exists(), "old entry must go even though a sibling is fresh"
    assert not (inc / "old.o").exists()
    assert (inc / "crate-new/s-2.bin").exists(), "fresh entry must stay"
    assert inc.is_dir(), "the cache directory itself is never removed"
    assert not (deps / "libold-1.rlib").exists()
    assert (deps / "libnew-2.rlib").exists()
    assert r["removed_bytes"] > 0


def test_report_has_one_aggregate_row_per_cache_directory(cache):
    now = time.time() + 9 * 86400
    inc = cache / "debug/incremental"
    for i in range(3):
        (inc / f"fresh-{i}").write_bytes(b"f")
        _age(inc / f"fresh-{i}", now)
    r = execute(cache, apply=True)
    rows = [e for e in r["entries"] if e.get("path") == str(inc)]
    assert len(rows) == 1, r["entries"]
    row = rows[0]
    assert row["removed"] == 1 and row["preserved"] == 3
    assert row["reasons"] == {"used or changed within seven days": 3}
    assert row["bytes"] > 0
    assert not any(str(inc) + "/" in str(e.get("path", "")) for e in r["entries"]), \
        "audit must not list individual files"


def test_dry_run_counts_would_remove_without_deleting(cache):
    r = execute(cache)
    row = next(e for e in r["entries"] if e.get("path") == str(cache / "debug/incremental"))
    assert row["would_remove"] == 1 and row["removed"] == 0
    assert (cache / "debug/incremental/old.o").exists()


def test_symlinked_entry_is_kept_and_does_not_block_old_siblings(cache, tmp_path):
    secret = tmp_path / "memory.txt"
    secret.write_text("irreplaceable")
    link = cache / "debug/incremental/escape"
    link.symlink_to(secret)
    execute(cache, apply=True)
    assert link.is_symlink() and secret.read_text() == "irreplaceable"
    assert not (cache / "debug/incremental/old.o").exists()


def test_reference_to_one_entry_keeps_only_that_entry(cache):
    inc = cache / "debug/incremental"
    (inc / "in-use.o").write_bytes(b"u" * 1024)
    execute(cache, apply=True, probe=lambda: ({str(inc / "in-use.o")}, set()))
    assert (inc / "in-use.o").exists()
    assert not (inc / "old.o").exists()


# --- Discovery of the other Cargo targets in the same repository.

def _tagged_target(path):
    (path / "debug").mkdir(parents=True)
    (path / "CACHEDIR.TAG").write_text(TAG)
    for name in LOCKS:
        (path / "debug" / name).touch()
    (path / "debug/incremental").mkdir()
    (path / "debug/incremental/old.o").write_bytes(b"cache" * 1024)
    return path


def test_sibling_target_directories_are_discovered(tmp_path):
    repo = tmp_path / "repo"
    primary = _tagged_target(repo / "target")
    other = _tagged_target(repo / "target-worktree")
    (repo / "targets.txt").write_text("a file, not a target")
    (repo / "src").mkdir()
    tmp = tmp_path / "tmp"
    tmp.mkdir()
    found = clean.discover_targets(primary, tmp_root=tmp)
    assert found[0] == primary
    assert other in found
    assert repo / "src" not in found and repo / "targets.txt" not in found


def test_linked_worktree_targets_are_discovered_from_git_metadata(tmp_path):
    repo = tmp_path / "repo"
    primary = _tagged_target(repo / "target")
    wt = tmp_path / "wt" / "feature-x"
    wt_target = _tagged_target(wt / "target")
    meta = repo / ".git/worktrees/feature-x"
    meta.mkdir(parents=True)
    (meta / "gitdir").write_text(f"{wt}/.git\n")
    gone = repo / ".git/worktrees/gone"
    gone.mkdir(parents=True)
    (gone / "gitdir").write_text(f"{tmp_path}/missing/.git\n")
    tmp = tmp_path / "tmp"
    tmp.mkdir()
    found = clean.discover_targets(primary, tmp_root=tmp)
    assert wt_target in found
    assert tmp_path / "missing/target" not in found
    r = clean.run_cleanup(found, apply=True, now=time.time() + 9 * 86400,
                          probe=lambda: (set(), set()))
    assert not (wt_target / "debug/incremental/old.o").exists(), r


def test_discovered_target_without_cache_tag_is_kept_with_a_reason(tmp_path):
    repo = tmp_path / "repo"
    primary = _tagged_target(repo / "target")
    copied = _tagged_target(repo / "target-copy")
    (copied / "CACHEDIR.TAG").unlink()
    tmp = tmp_path / "tmp"
    tmp.mkdir()
    found = clean.discover_targets(primary, tmp_root=tmp)
    assert copied in found, "untagged candidates are reported, not silently skipped"
    r = clean.run_cleanup(found, apply=True, now=time.time() + 9 * 86400,
                          probe=lambda: (set(), set()))
    assert (copied / "debug/incremental/old.o").exists()
    row = next(e for e in r["entries"] if e.get("path") == str(copied))
    assert row["status"] == "preserved" and "tag" in row["reason"]


def test_discovery_is_capped(tmp_path, monkeypatch):
    repo = tmp_path / "repo"
    primary = _tagged_target(repo / "target")
    for i in range(5):
        (repo / f"target-{i}").mkdir()
    tmp = tmp_path / "tmp"
    tmp.mkdir()
    monkeypatch.setattr(clean, "MAX_TARGETS", 3)
    found = clean.discover_targets(primary, tmp_root=tmp)
    assert len(found) == 3 and found[0] == primary


def test_release_profile_of_a_sibling_is_never_touched(tmp_path):
    repo = tmp_path / "repo"
    primary = _tagged_target(repo / "target")
    other = _tagged_target(repo / "target-worktree")
    (other / "release").mkdir()
    (other / "release/kage").write_bytes(b"bin")
    clean.run_cleanup([primary, other], apply=True, now=time.time() + 9 * 86400,
                      probe=lambda: (set(), set()))
    assert (other / "release/kage").read_bytes() == b"bin"


def test_a_mount_inside_the_target_preserves_the_whole_target(cache, monkeypatch):
    # A bind mount on the same filesystem passes the device checks; only the
    # mount table shows that the old entry belongs to somewhere else.
    monkeypatch.setattr(clean, "mount_points", lambda: [Path("/"), cache / "debug" / "incremental"])
    r = execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists(), "a mounted cache must not be reaped"
    assert any(e.get("reason") == "mount point inside target" for e in r["entries"]), r


def test_mounts_outside_the_target_do_not_block_cleanup(cache, monkeypatch):
    monkeypatch.setattr(clean, "mount_points", lambda: [Path("/"), cache.parent / "elsewhere"])
    execute(cache, apply=True)
    assert not (cache / "debug/incremental/old.o").exists()


def test_an_undecodable_worktree_path_does_not_stop_discovery(tmp_path):
    repo = tmp_path / "repo"
    primary = _tagged_target(repo / "target")
    meta = repo / ".git/worktrees/odd"
    meta.mkdir(parents=True)
    (meta / "gitdir").write_bytes(b"/tmp/\xff\xfe-odd/.git\n")
    tmp = tmp_path / "tmp"
    tmp.mkdir()
    found = clean.discover_targets(primary, tmp_root=tmp)
    assert primary in found


def test_a_reference_deep_inside_a_child_preserves_that_child(cache):
    session = cache / "debug/incremental/session"
    session.mkdir()
    (session / "a.o").write_bytes(b"x")
    execute(cache, apply=True, probe=lambda: ({str(session / "a.o")}, set()))
    assert (session / "a.o").exists(), "an entry with an open file below it stays"
    assert not (cache / "debug/incremental/old.o").exists(), "unrelated old entries still go"


@pytest.mark.parametrize("where", ["debug/incremental", "debug", ""])
def test_a_process_inside_the_cache_directory_preserves_it(cache, where):
    # Its cwd lets it open any entry by a relative name after the probe.
    cwd = str(cache / where) if where else str(cache)
    r = execute(cache, apply=True, probe=lambda: ({cwd}, set()))
    assert (cache / "debug/incremental/old.o").exists()
    rows = [e for e in r["entries"] if e.get("reasons")]
    assert any("cache directory in use by a live process" in e["reasons"] for e in rows), r


class _Hung(Exception):
    pass


def test_a_fifo_cache_tag_is_preserved_without_hanging(cache):
    import signal
    tag = cache / "CACHEDIR.TAG"
    tag.unlink()
    os.mkfifo(tag)

    def hung(*_):
        raise _Hung()  # Not an OSError, so the cleanup cannot swallow it.

    old = signal.signal(signal.SIGALRM, hung)
    signal.alarm(5)
    try:
        r = execute(cache, apply=True)
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM, old)
    assert (cache / "debug/incremental/old.o").exists()
    assert any(e.get("reason") == "missing or invalid Cargo cache tag" for e in r["entries"]), r


# --- An entry the cleanup set out to remove but did not is a problem, with its cause.

def _row(r, cache, name="incremental"):
    return next(e for e in r["entries"] if e.get("path") == str(cache / "debug" / name))


def _aside(inc):
    return [p for p in inc.iterdir() if p.name.startswith(".kage-reap-")]


def _probe_after_move(act):
    """Probe stub: the first two calls are the checks before anything moves;
    the third comes after the entries were moved aside, before deletion."""
    calls = []

    def probe():
        calls.append(1)
        if len(calls) == 3:
            return act() or (set(), set())
        return set(), set()
    return probe


def test_a_quiet_run_reports_no_problems(cache):
    r = execute(cache, apply=True)
    row = _row(r, cache)
    assert row["removed"] == 1 and row["failed"] == 0 and row["problems"] == [], row


def test_a_failed_deletion_is_a_problem_with_its_cause(cache):
    inc = cache / "debug/incremental"
    stuck = inc / "crate-stuck"
    stuck.mkdir()
    (stuck / "s.bin").write_bytes(b"s")
    os.chmod(stuck, 0o500)  # its file cannot be unlinked
    try:
        r = execute(cache, apply=True)
    finally:
        for p in inc.iterdir():
            if p.is_dir():
                os.chmod(p, 0o700)
    row = _row(r, cache)
    assert row["failed"] == 1 and row["removed"] == 1, row
    assert row["preserved"] == 0, "a failure is not a choice to keep"
    [problem] = row["problems"]
    assert problem["path"] == str(stuck)
    assert "沒有權限" in problem["reason"] and "Permission denied" in problem["reason"], problem
    [aside] = _aside(inc)
    assert (aside / "s.bin").exists(), "what could not be deleted is not lost"
    assert str(aside) in problem["reason"], "the report says where the remains are"


def test_an_unwritable_cache_directory_reports_what_it_could_not_delete(cache):
    inc = cache / "debug/incremental"
    os.chmod(inc, 0o500)
    try:
        r = execute(cache, apply=True)
    finally:
        os.chmod(inc, 0o700)
    row = _row(r, cache)
    assert row["failed"] == 1 and row["removed"] == 0 and row["preserved"] == 0, row
    assert (inc / "old.o").exists()
    assert "沒有權限" in row["problems"][0]["reason"], row


def test_an_entry_replaced_after_the_check_is_not_deleted_and_is_a_problem(cache):
    old = cache / "debug/incremental/old.o"
    calls = []

    def probe():
        calls.append(1)
        if len(calls) == 2:
            # The old file stays alive under another name, so the newcomer
            # cannot reuse its inode number: the check before the move sees it.
            old.rename(old.with_name("kept.o"))
            old.write_bytes(b"new build output")
        return set(), set()
    r = execute(cache, apply=True, probe=probe)
    assert old.read_bytes() == b"new build output"
    row = _row(r, cache)
    assert row["failed"] == 1 and row["removed"] == 0, row
    assert "被換掉" in row["problems"][0]["reason"], row


def test_an_entry_rewritten_while_aside_is_put_back_and_is_a_problem(cache):
    inc = cache / "debug/incremental"
    os.utime(inc / "old.o", (1, 1))  # so the rewrite's new mtime cannot coincide

    def rewrite():
        [aside] = _aside(inc)
        with aside.open("r+b") as f:  # a writer that opened it before the move
            f.write(b"rewritten")
    r = execute(cache, apply=True, probe=_probe_after_move(rewrite))
    assert (inc / "old.o").read_bytes().startswith(b"rewritten"), "put back under its name"
    assert not _aside(inc)
    row = _row(r, cache)
    assert row["failed"] == 1 and row["removed"] == 0, row
    assert "被改過" in row["problems"][0]["reason"] and "放回" in row["problems"][0]["reason"]


def test_a_file_added_inside_while_aside_puts_the_entry_back(cache):
    inc = cache / "debug/incremental"
    crate = inc / "crate"
    crate.mkdir()
    (crate / "a.o").write_bytes(b"a")

    def add():
        aside = next(p for p in _aside(inc) if p.is_dir())
        (aside / "b.o").write_bytes(b"b")
    r = execute(cache, apply=True, probe=_probe_after_move(add))
    assert (crate / "a.o").exists() and (crate / "b.o").exists()
    assert not (inc / "old.o").exists(), "the unchanged sibling still goes"
    row = _row(r, cache)
    assert row["failed"] == 1 and row["removed"] == 1, row


@pytest.mark.parametrize("how", ["path", "inode"])
def test_an_entry_opened_while_aside_is_put_back_and_is_a_problem(cache, how):
    inc = cache / "debug/incremental"

    def opened():
        [aside] = _aside(inc)
        if how == "path":
            return {str(aside)}, set()
        st = aside.stat()
        return set(), {(st.st_dev, st.st_ino)}
    r = execute(cache, apply=True, probe=_probe_after_move(opened))
    assert (inc / "old.o").exists() and not _aside(inc)
    row = _row(r, cache)
    assert row["failed"] == 1 and "有程式打開" in row["problems"][0]["reason"], row


def test_a_failed_last_probe_puts_entries_back(cache):
    inc = cache / "debug/incremental"

    def fails():
        raise PermissionError("cannot inspect")
    r = execute(cache, apply=True, probe=_probe_after_move(fails))
    assert (inc / "old.o").exists() and not _aside(inc)
    assert _row(r, cache)["failed"] == 1


def test_an_entry_that_cannot_go_back_stays_aside_and_says_where(cache):
    inc = cache / "debug/incremental"
    os.utime(inc / "old.o", (1, 1))

    def rewrite_and_rebuild():
        [aside] = _aside(inc)
        with aside.open("r+b") as f:
            f.write(b"rewritten")
        (inc / "old.o").write_bytes(b"rebuilt meanwhile")
    r = execute(cache, apply=True, probe=_probe_after_move(rewrite_and_rebuild))
    assert (inc / "old.o").read_bytes() == b"rebuilt meanwhile", "never overwrite the newcomer"
    [aside] = _aside(inc)
    assert aside.read_bytes().startswith(b"rewritten")
    row = _row(r, cache)
    assert row["failed"] == 1 and str(aside) in row["problems"][0]["reason"], row


def test_the_problem_list_is_capped_but_the_count_is_not(cache):
    inc = cache / "debug/incremental"
    for i in range(7):
        (inc / f"x{i}.o").write_bytes(b"x")
    os.chmod(inc, 0o500)
    try:
        r = execute(cache, apply=True)
    finally:
        os.chmod(inc, 0o700)
    row = _row(r, cache)
    assert row["failed"] == 8 and len(row["problems"]) == 5, row


def test_remains_left_aside_go_through_the_normal_checks_later(cache):
    inc = cache / "debug/incremental"
    left = inc / ".kage-reap-0123456789abcdef"
    left.mkdir()
    (left / "s.bin").write_bytes(b"s")
    r = execute(cache, apply=True)
    assert not left.exists(), "old remains are reaped like any other entry"
    assert _row(r, cache)["failed"] == 0


def test_without_an_atomic_no_replace_rename_nothing_is_deleted(cache, monkeypatch):
    import ctypes
    monkeypatch.setattr(clean, "_renameat2", lambda: (None, ctypes))
    r = execute(cache, apply=True)
    assert (cache / "debug/incremental/old.o").exists()
    row = _row(r, cache)
    assert row["failed"] == 1 and "renameat2" in row["problems"][0]["reason"], row


@pytest.mark.parametrize("layout", ["inside_entries", "entries_themselves"])
def test_hardlinks_shared_by_two_entries_do_not_look_changed(cache, layout):
    # Removing one name of a file changes the other name's link count and
    # ctime, not its data: the second entry must still go, with no problem.
    ex = cache / "debug/examples"
    ex.mkdir()
    if layout == "inside_entries":
        (ex / "a").mkdir()
        (ex / "b").mkdir()
        (ex / "a/bin").write_bytes(b"x" * 4096)
        os.link(ex / "a/bin", ex / "b/bin")
    else:
        (ex / "demo-1a2b").write_bytes(b"x" * 4096)
        os.link(ex / "demo-1a2b", ex / "demo")
    r = execute(cache, apply=True)
    assert list(ex.iterdir()) == [], list(ex.iterdir())
    row = _row(r, cache, "examples")
    assert row["failed"] == 0 and row["removed"] == 2, row


def test_a_metadata_change_to_a_directory_inside_puts_the_entry_back(cache):
    # Only files with several names are compared loosely; a directory inside
    # the entry keeps its full comparison, ctime included.
    inc = cache / "debug/incremental"
    crate = inc / "crate"
    (crate / "sub").mkdir(parents=True)
    (crate / "sub/a.o").write_bytes(b"a")

    def touch_ctime():
        aside = next(p for p in _aside(inc) if p.is_dir())
        os.chown(aside / "sub", os.getuid(), os.getgid())  # ctime only
    r = execute(cache, apply=True, probe=_probe_after_move(touch_ctime))
    assert (crate / "sub/a.o").exists()
    assert _row(r, cache)["failed"] == 1


# --- A same-user process that refuses inspection is skipped only when its
# command line shows nothing to do with a Cargo cache.

UNRELATED = b"/usr/lib/session-manager\0--user\0"
REFUSED = "cannot inspect a live same-user process"
# Above any real process id, so a fake entry is never mistaken for this process.
PID = 99999901


class FakeProc:
    """A stand-in /proc. A process may refuse to show its open files or its
    mappings, as one with extra privileges does; its command line stays
    world-readable unless hidden on purpose."""

    def __init__(self, root):
        self.root = root
        self.calls = 0
        self._closed = []

    def add(self, pid=PID, cmdline=UNRELATED, *, refuses="fd", hide_cmdline=False, stat=None):
        proc = self.root / str(pid)
        (proc / "fd").mkdir(parents=True)
        (proc / "cwd").symlink_to("/", target_is_directory=True)
        (proc / "exe").symlink_to("/bin/false")
        (proc / "maps").write_text("")
        if cmdline is not None:
            (proc / "cmdline").write_bytes(cmdline)
        if stat is not None:
            (proc / "stat").write_bytes(stat)
        for name in filter(None, [refuses, "cmdline" if hide_cmdline else None]):
            os.chmod(proc / name, 0)
            self._closed.append(proc / name)
        return proc

    def probe(self):
        self.calls += 1
        return clean.process_references(self.root)

    def reopen(self):
        for path in self._closed:
            os.chmod(path, 0o700)  # so the temporary directory can be removed


@pytest.fixture
def procs(tmp_path):
    fake = FakeProc(tmp_path / "proc")
    yield fake
    fake.reopen()


def _skipped(r):
    [row] = [e for e in r["entries"] if e.get("status") == "process_scan"]
    return row["uninspectable_processes_skipped"]


@pytest.mark.parametrize("refuses", ["fd", "maps"])
def test_an_uninspectable_process_with_an_unrelated_command_does_not_block_cleanup(
        cache, procs, refuses):
    procs.add(refuses=refuses)
    r = execute(cache, apply=True, probe=procs.probe)
    assert not (cache / "debug/incremental/old.o").exists(), r
    assert _row(r, cache)["removed"] == 1 and _row(r, cache)["preserved"] == 0, r
    assert _skipped(r) == 1, "the report says how many processes were skipped"


# Each command line fails exactly one condition: the ones naming a cache path
# are not build tools, and the build tools name no cache path.
MAY_USE_THE_CACHE = {
    "cache path in a later argument": b"/usr/bin/helper\0--dir\0/srv/build/target/debug\0",
    "program run from a cache": b"/srv/build/target/debug/deps/unit-1a2b3c\0",
    "cargo": b"/opt/rust/bin/cargo\0test\0",
    "rustc": b"rustc\0--crate-name\0unit\0",
    "rustdoc": b"/opt/rust/bin/rustdoc\0--test\0",
    "clippy-driver": b"clippy-driver\0--edition=2021\0",
    "cargo-mutants": b"/opt/rust/bin/cargo-mutants\0mutants\0",
    "cargo-nextest": b"cargo-nextest\0nextest\0run\0",
    "any other cargo subcommand": b"cargo-anything\0",
    "empty command line": b"",
    "only separators": b"\0\0",
    "no program name": b"\0--user\0",
}


@pytest.mark.parametrize("cmdline", MAY_USE_THE_CACHE.values(), ids=MAY_USE_THE_CACHE.keys())
def test_an_uninspectable_process_that_may_use_the_cache_still_blocks_cleanup(
        cache, procs, cmdline):
    procs.add(cmdline=cmdline)
    r = execute(cache, apply=True, probe=procs.probe)
    assert (cache / "debug/incremental/old.o").exists(), "unknown state means preserve"
    assert _row(r, cache)["reasons"] == {REFUSED: 1}, r
    assert _skipped(r) == 0, "a process that blocks the cleanup was not skipped"


@pytest.mark.parametrize("how", ["no permission", "missing"])
def test_an_uninspectable_process_with_an_unreadable_command_still_blocks_cleanup(
        cache, procs, how):
    if how == "missing":
        procs.add(cmdline=None)
    else:
        procs.add(hide_cmdline=True)
    r = execute(cache, apply=True, probe=procs.probe)
    assert (cache / "debug/incremental/old.o").exists()
    assert _row(r, cache)["reasons"] == {REFUSED: 1}, r
    assert _skipped(r) == 0


@pytest.mark.parametrize("broken, reason", [
    ("fd is not a directory", REFUSED),
    ("bad device number", REFUSED),
    ("malformed map", "unrecognised process map"),
])
def test_other_inspection_failures_still_block_cleanup_whatever_the_command(
        cache, procs, broken, reason):
    # Only a refusal for lack of permission is weighed against the command
    # line; any other failure to read a live process preserves as before.
    proc = procs.add(refuses=None)
    if broken == "fd is not a directory":
        (proc / "fd").rmdir()
        (proc / "fd").write_text("")
    elif broken == "bad device number":
        (proc / "maps").write_text("1000-2000 r--p 00000000 zz:zz 7 /srv/lib.so\n")
    else:
        (proc / "maps").write_text("garbage\n")
    r = execute(cache, apply=True, probe=procs.probe)
    assert (cache / "debug/incremental/old.o").exists()
    assert _row(r, cache)["reasons"] == {reason: 1}, r
    assert _skipped(r) == 0


def test_skipping_an_uninspectable_process_keeps_checking_the_others(cache, procs):
    inc = cache / "debug/incremental"
    (inc / "in-use.o").write_bytes(b"u" * 1024)
    procs.add()
    reader = procs.add(PID + 1, b"/srv/app/server\0", refuses=None)
    (reader / "fd/7").symlink_to(inc / "in-use.o")
    r = execute(cache, apply=True, probe=procs.probe)
    assert (inc / "in-use.o").exists(), "an inspectable process still protects what it holds"
    assert not (inc / "old.o").exists(), "the unreferenced old entry goes"
    assert _skipped(r) == 1


def test_an_inspectable_process_is_judged_by_its_references_not_its_command(cache, procs):
    # The command line is consulted only when inspection is refused.
    procs.add(cmdline=b"/opt/rust/bin/cargo\0build\0--target-dir\0/srv/build/target\0",
              refuses=None)
    r = execute(cache, apply=True, probe=procs.probe)
    assert not (cache / "debug/incremental/old.o").exists(), r
    assert _skipped(r) == 0


def test_what_was_read_before_the_refusal_still_counts(cache, procs):
    # The working directory was read before the open files were refused.
    proc = procs.add()
    (proc / "cwd").unlink()
    (proc / "cwd").symlink_to(cache / "debug", target_is_directory=True)
    r = execute(cache, apply=True, probe=procs.probe)
    assert (cache / "debug/incremental/old.o").exists()
    assert "cache directory in use by a live process" in _row(r, cache)["reasons"], r


def test_the_report_counts_each_skipped_process_once(cache, procs):
    procs.add()
    procs.add(PID + 1, b"(session-helper)\0", refuses="maps")
    r = execute(cache, apply=True, probe=procs.probe)
    assert procs.calls == 3, "two checks before the move and one after it"
    assert _skipped(r) == 2, "processes, not sightings"


def test_the_report_says_when_no_process_was_skipped(cache):
    assert _skipped(execute(cache, apply=True)) == 0
    assert _skipped(execute(cache)) == 0, "a dry run reports it too"


def test_without_an_injected_probe_the_process_scan_runs_and_its_skips_are_reported(
        cache, monkeypatch):
    scans = []

    def scan():
        scans.append(1)
        return set(), set(), {str(PID)}
    monkeypatch.setattr(clean, "process_references", scan)
    r = clean.run_cleanup([cache], apply=True, now=time.time() + 9 * 86400)
    assert scans, "the real entry point inspects processes by default"
    assert not (cache / "debug/incremental/old.o").exists()
    assert _skipped(r) == 1


def test_the_process_scan_names_the_processes_it_skipped(procs):
    procs.add()
    procs.add(PID + 1, refuses=None)
    paths, inodes, skipped = clean.process_references(procs.root)
    assert skipped == {str(PID)}
    assert "/bin/false" in paths, "inspectable processes are read as before"


# --- A process that has ended but was not yet collected by its parent.

def _stat(state, threads, name=b"helper"):
    """The start of a /proc/<pid>/stat line: the state is field 3 and the
    number of threads field 20."""
    return b"%d (%s) %s 1 %s %d 0 0 0 0\n" % (
        PID, name, state, b" ".join([b"0"] * 15), threads)


@pytest.mark.parametrize("name", [b"helper", b"a) S 1 (b", b"\xff\xfe"],
                         ids=["plain", "parentheses in the name", "undecodable name"])
def test_an_exited_process_awaiting_collection_does_not_block_cleanup(cache, procs, name):
    procs.add(cmdline=b"", stat=_stat(b"Z", 1, name))
    r = execute(cache, apply=True, probe=procs.probe)
    assert not (cache / "debug/incremental/old.o").exists(), r
    assert _skipped(r) == 0, "it holds nothing, so nothing was left unexamined"


@pytest.mark.parametrize("stat", [
    _stat(b"Z", 2), _stat(b"S", 1), _stat(b"D", 1), b"", b"99999901 (helper) Z 1\n",
], ids=["other threads still run", "sleeping", "waiting for disk", "empty", "cut short"])
def test_a_process_not_known_to_have_exited_still_blocks_cleanup(cache, procs, stat):
    procs.add(cmdline=b"", stat=stat)
    r = execute(cache, apply=True, probe=procs.probe)
    assert (cache / "debug/incremental/old.o").exists()
    assert _row(r, cache)["reasons"] == {REFUSED: 1}, r


# Ends its first thread only, by the raw system call; another one keeps running
# until its input is closed.
FIRST_THREAD_ENDS = """
import ctypes, os, threading
threading.Thread(target=lambda: (os.read(0, 1), os._exit(0))).start()
ctypes.CDLL(None).syscall({"x86_64": 60, "aarch64": 93}[os.uname().machine], 0)
"""


def _wait_for_zombie(pid):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] == "Z":
            return
        time.sleep(0.01)
    pytest.fail("the process did not reach the expected state")


@pytest.mark.skipif(sys.platform != "linux" or os.uname().machine not in ("x86_64", "aarch64"),
                    reason="needs a Linux /proc and a known system call number")
@pytest.mark.parametrize("still_running", [False, True],
                         ids=["whole process ended", "only its first thread ended"])
def test_real_exited_processes_are_told_apart_from_running_ones(cache, procs, still_running):
    # The kernel shows both with the same state, an empty command line and
    # refused open files, but the second one still sits in the cache.
    code = FIRST_THREAD_ENDS if still_running else ""
    child = subprocess.Popen([sys.executable, "-I", "-c", code], cwd=cache / "debug",
                             stdin=subprocess.PIPE)
    try:
        _wait_for_zombie(child.pid)
        procs.root.mkdir()
        (procs.root / str(child.pid)).symlink_to(f"/proc/{child.pid}", target_is_directory=True)
        r = execute(cache, apply=True, probe=procs.probe)
    finally:
        child.kill()
        child.communicate()
    assert (cache / "debug/incremental/old.o").exists() == still_running, r
    assert _skipped(r) == 0
