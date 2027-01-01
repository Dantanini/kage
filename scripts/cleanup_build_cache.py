#!/usr/bin/env python3
"""Reap idle entries of Cargo debug cache directories, never source/release/user data.

Linux local filesystems only. Dry run unless --apply. Within each tagged target's
debug profile, every direct child of incremental, deps, build, .fingerprint and
examples is judged independently: one fresh, referenced or odd entry preserves
only itself, never its siblings. A cache tag is necessary, not sufficient:
existing Cargo locks, ownership, age and process references are also checked.
Unknown state means preserve. The one exception is a same-user process which
refuses inspection: it is skipped, and counted in the report, when its command
line shows neither a build tool nor a target path. An entry chosen for removal
is first moved aside under a private name, checked again and only then deleted;
if it changed, was opened meanwhile or could not be deleted, it is a reported
problem with its cause. The report has one aggregate row per cache directory
and one row for the process scan. No LLM, shell, sudo or cargo plugin.
"""
import argparse
from contextlib import ExitStack
import errno
from functools import lru_cache
import grp
import json
import os
from pathlib import Path
import pwd
import re
import secrets
import shutil
import stat
import sys
import time

TAG = b"Signature: 8a477f597d28d172789f06886806bc55"
LOCKS = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
# Final debug binaries and every unknown entry stay in place too.
CACHE_DIRS = ("incremental", "deps", "build", ".fingerprint", "examples")
MIN_AGE = 7 * 86400
MAX_ENTRIES = 200_000
MAX_TARGETS = 64
MAX_REASONS = 8
MAX_PROBLEMS = 5
LOCAL_FS = {"ext4", "xfs", "btrfs", "tmpfs"}
# Programs that read or write a Cargo cache, besides every "cargo-" subcommand.
BUILD_TOOLS = {"cargo", "rustc", "rustdoc", "clippy-driver"}
# Entries are moved aside under this prefix right before deletion. Remains left
# by an interrupted or failed deletion are ordinary entries on later nights.
ASIDE = ".kage-reap-"
RENAME_NOREPLACE = 1
CAUSES = {errno.EACCES: "沒有權限", errno.EPERM: "沒有權限", errno.EBUSY: "正在被使用",
          errno.EROFS: "磁碟唯讀", errno.ENOENT: "已被別的程式移走"}


class Preserve(Exception):
    pass


def identity(st):
    return st.st_dev, st.st_ino


@lru_cache(maxsize=128)
def private_group(gid):
    group = grp.getgrgid(gid)
    members = {pwd.getpwnam(n).pw_uid for n in group.gr_mem}
    members.update(p.pw_uid for p in pwd.getpwall() if p.pw_gid == gid)
    return members == {os.getuid()}


def unsafe_permissions(st):
    if st.st_mode & 0o002:
        return True
    if st.st_mode & 0o020:
        return not private_group(st.st_gid)
    return False


def unescape(value):
    return re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), value)


def checked_path(path):
    """Do not canonicalize a symlink into an apparently safe target."""
    path = Path(path)
    if not path.is_absolute() or ".." in path.parts:
        raise Preserve("non-absolute or traversing path")
    for parent in (*reversed(path.parents), path):
        if parent.is_symlink():
            raise Preserve("symlink in path")
    st = path.stat()
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.getuid() or unsafe_permissions(st):
        raise Preserve("directory ownership or permissions are not private enough")
    return st


def local_filesystem(path):
    matches = []
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        fields = line.split()
        mount = Path(unescape(fields[4]))
        if path == mount or mount in path.parents:
            matches.append((len(mount.parts), fields[fields.index("-") + 1]))
    if not matches or max(matches)[1] not in LOCAL_FS:
        raise Preserve("unsupported filesystem/locking semantics")


def mount_points():
    return [Path(unescape(line.split()[4]))
            for line in Path("/proc/self/mountinfo").read_text().splitlines()]


def no_mount_within(path):
    """A bind mount on the same filesystem passes every device check, so a
    target with any mount point at or below it is preserved as a whole."""
    for mount in mount_points():
        if mount == path or path in mount.parents:
            raise Preserve("mount point inside target")


def process_links(proc):
    """The working directory and program come first, so they still count when
    the open files are refused."""
    yield proc / "cwd"
    yield proc / "exe"
    yield from (proc / "fd").iterdir()


def exited(proc):
    """A zombie holds no file, directory or mapping any more.

    The kernel shows the same state, and the same empty command line, when only
    the first thread of a process has ended. Its other threads may still use
    the cache, so a zombie counts as exited only when no other thread is left.
    """
    try:
        text = (proc / "stat").read_text(errors="replace")
    except OSError:
        return False
    # "pid (name) state ...": the name may itself hold spaces and parentheses.
    fields = text.rpartition(")")[2].split()
    return len(fields) > 17 and fields[0] == "Z" and fields[17] == "1"


def unrelated_command(proc):
    """Whether the command line of an uninspectable process, which stays
    readable, shows nothing to do with a Cargo cache. No answer means no."""
    try:
        raw = (proc / "cmdline").read_bytes()
    except OSError:
        return False
    argv = [os.fsdecode(arg) for arg in raw.rstrip(b"\0").split(b"\0")]
    name = os.path.basename(argv[0])
    if not name or name in BUILD_TOOLS or name.startswith("cargo-"):
        return False
    return not any("target" in arg for arg in argv)


def process_references(proc_root=Path("/proc")):
    """Inspect same-UID processes, including all agents and their children.

    Returns the referenced paths, the referenced inodes and the ids of the
    processes skipped without a full inspection. A process with extra
    privileges, such as a session manager, refuses inspection for as long as it
    runs; it is skipped only when its command line is unrelated to Cargo caches.
    Any other permission error on a live same-user process is uncertainty, not
    evidence of idleness. Other users' private files are never inspected.
    Normal Cargo writers are excluded by locks held across both this scan and
    deletion.
    """
    paths, inodes, skipped = set(), set(), set()
    for proc in proc_root.iterdir():
        if not proc.name.isdigit() or proc.name == str(os.getpid()):
            continue
        try:
            if proc.stat().st_uid != os.getuid():
                continue
            for link in process_links(proc):
                try:
                    dest = os.readlink(link).removesuffix(" (deleted)")
                    if dest.startswith("/"):
                        paths.add(unescape(dest))
                        inodes.add(identity(link.stat()))
                except FileNotFoundError:
                    pass  # Closed fd or a process which exited during the scan.
            with (proc / "maps").open() as maps:
                text = maps.read(8 * 1024 * 1024 + 1)
            if len(text) > 8 * 1024 * 1024:
                raise Preserve("process mappings exceed inspection budget")
            for line in text.splitlines():
                fields = line.split(maxsplit=5)
                if len(fields) < 5:
                    raise Preserve("unrecognised process map")
                major, minor = fields[3].split(":")
                if int(fields[4]):
                    inodes.add((os.makedev(int(major, 16), int(minor, 16)), int(fields[4])))
                if len(fields) == 6 and fields[5].startswith("/"):
                    paths.add(unescape(fields[5].removesuffix(" (deleted)")))
        except FileNotFoundError:
            continue  # Process exited, not an unreadable live process.
        except PermissionError as e:
            if exited(proc):
                continue
            if not unrelated_command(proc):
                raise Preserve("cannot inspect a live same-user process") from e
            skipped.add(proc.name)
        except (OSError, ValueError) as e:
            raise Preserve("cannot inspect a live same-user process") from e
    return paths, inodes, skipped


def covered_paths(paths):
    """Every referenced path and all of its ancestors, built once per probe so
    each entry is one set lookup instead of a scan over every open path."""
    covered = set()
    for p in paths:
        p = Path(p)
        covered.add(str(p))
        covered.update(map(str, p.parents))
    return covered


def referenced(child, objects, inodes, covered):
    return bool(objects.keys() & inodes) or str(child) in covered


def fingerprint(st):
    return st.st_mode, st.st_size, st.st_mtime_ns, st.st_ctime_ns, st.st_nlink


def inventory(path, device, now, deadline, used=None):
    """Reject the whole child on symlinks, mounts, special files or fresh data.

    Returns every object's identity mapped to its metadata, so the entry can be
    compared again right before deletion. `used` is a one-element list counting
    entries across a whole cache directory, so the inspection budget bounds the
    directory and not each child.
    """
    objects, allocated = {}, 0
    used = used if used is not None else [0]
    stack = [path]
    while stack:
        p = stack.pop()
        used[0] += 1
        if used[0] > MAX_ENTRIES or time.monotonic() > deadline:
            raise Preserve("inspection budget exceeded")
        st = p.lstat()
        if st.st_dev != device or st.st_uid != os.getuid() or unsafe_permissions(st):
            raise Preserve("foreign device, owner or writable permissions")
        if not (stat.S_ISDIR(st.st_mode) or stat.S_ISREG(st.st_mode)):
            raise Preserve("symlink or special file")
        if max(st.st_mtime, st.st_ctime) > now - MIN_AGE:
            raise Preserve("used or changed within seven days")
        objects[identity(st)] = fingerprint(st)
        # Hardlinked artifacts may still occupy space via another name. Do not
        # claim those bytes as reclaimed; unlink never writes their contents.
        if stat.S_ISDIR(st.st_mode) or st.st_nlink == 1:
            allocated += st.st_blocks * 512
        if stat.S_ISDIR(st.st_mode):
            if os.path.ismount(p):
                raise Preserve("nested mount")
            stack.extend(p.iterdir())
    return objects, allocated, identity(path.lstat())


def note(counts, reason):
    """Count a reason, folding everything past eight distinct keys into "other"."""
    if reason not in counts and len(counts) >= MAX_REASONS:
        reason = "other"
    counts[reason] = counts.get(reason, 0) + 1


def open_cache_dir(profile, profile_fd, name, expected):
    """Validate a cache directory itself and return a descriptor for it."""
    st = os.lstat(profile / name)
    if not stat.S_ISDIR(st.st_mode):
        raise Preserve("cache directory is not a real directory")
    if st.st_dev != expected.st_dev or st.st_uid != os.getuid() or unsafe_permissions(st):
        raise Preserve("cache directory device, owner or permissions are not private enough")
    fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=profile_fd)
    try:
        if identity(os.fstat(fd)) != identity(st):
            raise Preserve("cache directory replaced during inspection")
    except BaseException:
        os.close(fd)
        raise
    return fd


@lru_cache(maxsize=1)
def _renameat2():
    import ctypes  # Imported only once the Linux path is taken.
    func = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
    if func is not None:
        func.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p,
                         ctypes.c_uint)
        func.restype = ctypes.c_int
    return func, ctypes


def rename_noreplace(src, dst, dir_fd):
    """Rename within one directory atomically, never replacing an existing name."""
    func, ctypes = _renameat2()
    if func is None:
        raise OSError(errno.ENOSYS, "renameat2 is unavailable")
    if func(dir_fd, os.fsencode(src), dir_fd, os.fsencode(dst), RENAME_NOREPLACE) != 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))


def cause(e):
    """A short reason in the report's language, followed by the system's own words."""
    return f"{CAUSES.get(e.errno, '系統錯誤')}（{e.strerror or e}）"


def fail(row, path, reason):
    """An entry chosen for removal is still there: count it and keep its cause."""
    row["failed"] += 1
    if len(row["problems"]) < MAX_PROBLEMS:
        row["problems"].append({"path": str(path), "reason": reason})


def put_back(cache_fd, cache_dir, aside, name, why):
    try:
        rename_noreplace(aside, name, cache_fd)
    except OSError as e:
        return f"{why}，放不回原處（{cause(e)}），留在 {cache_dir / aside}"
    return f"{why}，已放回原處，沒刪"


def unchanged(path, objects, top):
    """The moved entry still holds exactly the inspected objects, unmodified.

    Renaming updates the moved entry's own ctime (and on some filesystems a
    directory's mtime), so those are not compared; whatever was added, removed
    or rewritten below it differs by itself. A file which had several names
    when inspected loses a name whenever one of them is deleted, this run
    included: that changes its link count and ctime but not its data, so only
    its type, size and mtime are compared.
    """
    def view(key, meta):
        mode, size, mtime, _ctime, nlink = meta
        was = objects.get(key)
        if was is not None and not stat.S_ISDIR(was[0]) and was[4] > 1:
            return mode, size, mtime
        if key != top:
            return meta
        return mode, size, None if stat.S_ISDIR(mode) else mtime, nlink
    seen, stack = {}, [path]
    while stack:
        p = stack.pop()
        st = p.lstat()
        seen[identity(st)] = view(identity(st), fingerprint(st))
        if len(seen) > len(objects):
            return False
        if stat.S_ISDIR(st.st_mode):
            stack.extend(p.iterdir())
    return seen == {key: view(key, meta) for key, meta in objects.items()}


def remove(name, dir_fd):
    """Delete one moved entry, carrying on past errors; return the errors."""
    try:
        if not stat.S_ISDIR(os.stat(name, dir_fd=dir_fd, follow_symlinks=False).st_mode):
            os.unlink(name, dir_fd=dir_fd)
            return []
    except OSError as e:
        return [(name, e)]
    errors = []

    def record(_func, path, exc):
        errors.append((path, exc[1] if isinstance(exc, tuple) else exc))
    # fd-relative removal does not follow a replaced symlink.
    handler = "onexc" if sys.version_info >= (3, 12) else "onerror"
    shutil.rmtree(name, dir_fd=dir_fd, **{handler: record})
    return errors


def settle(cache_fd, cache_dir, moved, row, report, probe):
    """Delete the entries moved aside unless something changed after the check.

    Nothing can reach a moved entry by its old name, so only a process which
    already held it open can still touch it: a fresh probe finds those, and a
    second walk finds anything changed since the first inspection. Either sends
    the entry back under its old name. Every entry that stays is a reported
    problem.
    """
    try:
        paths, inodes = probe()
        covered = covered_paths(paths)
    except (OSError, Preserve, IndexError) as e:
        for name, child, _objects, _allocated, _child_id, aside in moved:
            fail(row, child, put_back(cache_fd, cache_dir, aside, name,
                                      f"清理途中無法確認有沒有程式在用（{e}）"))
        return
    for name, child, objects, allocated, child_id, aside in moved:
        if referenced(cache_dir / aside, objects, inodes, covered):
            fail(row, child, put_back(cache_fd, cache_dir, aside, name, "清理途中有程式打開它"))
            continue
        try:
            same = unchanged(cache_dir / aside, objects, child_id)
        except OSError:
            same = False
        if not same:
            fail(row, child, put_back(cache_fd, cache_dir, aside, name, "清理途中被改過"))
            continue
        errors = remove(aside, cache_fd)
        if errors:
            where, e = errors[0]
            inner = os.path.relpath(where, aside)
            what = "" if inner == "." else f"{inner} "
            fail(row, child, f"刪除失敗：{what}{cause(e)}；沒刪掉的留在 {cache_dir / aside}")
            continue
        row["removed"] += 1
        row["bytes"] += allocated
        report["removed_bytes"] += allocated


def reap_cache_dir(profile, profile_fd, name, expected, *, apply, now, probe, report, deadline):
    """Judge and reap every direct child of one cache directory independently."""
    cache_dir = profile / name
    try:
        cache_fd = open_cache_dir(profile, profile_fd, name, expected)
    except FileNotFoundError:
        return
    except (OSError, Preserve) as e:
        report["entries"].append({"path": str(cache_dir), "status": "preserved", "reason": str(e)})
        return
    row = {"path": str(cache_dir), "status": "scanned", "removed": 0, "would_remove": 0,
           "preserved": 0, "reasons": {}, "bytes": 0, "failed": 0, "problems": []}
    reasons = row["reasons"]
    try:
        eligible = []  # (child name, child path, objects, allocated, identity)
        used = [1]  # The cache directory itself counts toward the budget.
        for child_name in os.listdir(cache_fd):
            child = cache_dir / child_name
            try:
                objects, allocated, child_id = inventory(child, expected.st_dev, now, deadline, used)
            except (OSError, Preserve, IndexError) as e:
                row["preserved"] += 1
                note(reasons, str(e))
                continue
            eligible.append((child_name, child, objects, allocated, child_id))
        if eligible:
            try:
                # Only age-eligible children cause a process inspection, and a
                # second look afterwards catches a reader which appeared later.
                for _ in range(2):
                    paths, inodes = probe()
                    # A process sitting in the cache directory or above it (its
                    # cwd) may open any entry by a relative name later.
                    if any(str(d) in paths for d in (cache_dir, profile, profile.parent)):
                        raise Preserve("cache directory in use by a live process")
                    covered = covered_paths(paths)
                    kept = []
                    for item in eligible:
                        if time.monotonic() > deadline:
                            raise Preserve("inspection budget exceeded")
                        if referenced(item[1], item[2], inodes, covered):
                            row["preserved"] += 1
                            note(reasons, "cache inode referenced by a live process")
                        else:
                            kept.append(item)
                    eligible = kept
            except (OSError, Preserve, IndexError) as e:
                row["preserved"] += len(eligible)
                for _ in eligible:
                    note(reasons, str(e))
                eligible = []
        # From here on every entry was chosen for removal: one that stays is a
        # problem with its cause, not a choice to keep it.
        moved = []
        for child_name, child, objects, allocated, child_id in eligible:
            try:
                checked_path(profile)
                if (identity(profile.stat()) != identity(expected)
                        or identity(os.stat(child_name, dir_fd=cache_fd,
                                            follow_symlinks=False)) != child_id):
                    raise Preserve("replaced")
            except (OSError, Preserve, IndexError):
                fail(row, child, "清理途中被換掉或移走，沒刪")
                continue
            if not apply:
                row["would_remove"] += 1
                row["bytes"] += allocated
                continue
            # Moved aside within the same directory first, so nothing reaches
            # it by its old name while it is checked once more and deleted.
            # The cache directory, profile and every lock inode stay in place,
            # so a waiting Cargo cannot lock a different inode.
            aside = ASIDE + secrets.token_hex(8)
            try:
                rename_noreplace(child_name, aside, cache_fd)
            except OSError as e:
                fail(row, child, f"沒刪，{cause(e)}")
                continue
            moved.append((child_name, child, objects, allocated, child_id, aside))
        if moved:
            settle(cache_fd, cache_dir, moved, row, report, probe)
    finally:
        os.close(cache_fd)
    report["entries"].append(row)


def clean_target(target, *, apply, now, probe, report, deadline):
    import fcntl  # Import only after the Linux platform gate.
    target = Path(target)
    profile = target / "debug"
    checked_path(target)
    expected = checked_path(profile)
    local_filesystem(profile)
    no_mount_within(target)
    with ExitStack() as held:
        fd = os.open(profile, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        held.callback(os.close, fd)
        if identity(os.fstat(fd)) != identity(expected):
            raise Preserve("profile replaced during inspection")
        try:
            # Nonblocking: a FIFO in place of the tag must not hang the run.
            tag = os.open(target / "CACHEDIR.TAG", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except FileNotFoundError:
            raise Preserve("missing or invalid Cargo cache tag") from None
        held.callback(os.close, tag)
        tag_stat = os.fstat(tag)
        if (not stat.S_ISREG(tag_stat.st_mode) or tag_stat.st_uid != os.getuid()
                or unsafe_permissions(tag_stat) or tag_stat.st_nlink != 1
                or os.read(tag, 512).splitlines()[0] != TAG):
            raise Preserve("missing or invalid Cargo cache tag")
        for name in LOCKS:
            lock = os.open(name, os.O_RDWR | os.O_NOFOLLOW, dir_fd=fd)
            held.callback(os.close, lock)
            st = os.fstat(lock)
            if (not stat.S_ISREG(st.st_mode) or st.st_uid != os.getuid()
                    or st.st_nlink != 1 or unsafe_permissions(st)):
                raise Preserve("unsafe Cargo lock")
            # Nonblocking: nightly maintenance must never wait for a build.
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        for name in CACHE_DIRS:
            reap_cache_dir(profile, fd, name, expected, apply=apply, now=now,
                           probe=probe, report=report, deadline=deadline)


def run_cleanup(targets, *, apply=False, now=None, probe=None):
    report = {"removed_bytes": 0, "entries": []}
    if sys.platform != "linux" or os.getuid() == 0 or not shutil.rmtree.avoids_symlink_attacks:
        report["entries"].append({"status": "preserved", "reason": "unsupported platform or root identity"})
        return report
    scan = process_references if probe is None else probe
    skipped = set()

    def counting_probe():
        paths, inodes, *uninspected = scan()
        skipped.update(*uninspected)
        return paths, inodes
    # One invocation has a bounded scan even if a cache is unexpectedly huge.
    deadline = time.monotonic() + 45
    for target in list(dict.fromkeys(map(Path, targets)))[:MAX_TARGETS]:
        try:
            clean_target(target, apply=apply, now=time.time() if now is None else now,
                         probe=counting_probe, report=report, deadline=deadline)
        except (OSError, Preserve, IndexError, KeyError) as e:
            report["entries"].append({"path": str(target), "status": "preserved", "reason": str(e)})
    # Every night, zero included: how many processes were judged by their
    # command line alone.
    report["entries"].append({"status": "process_scan",
                              "uninspectable_processes_skipped": len(skipped)})
    return report


def sibling_targets(primary):
    """Real directories next to the primary target whose name starts with "target"."""
    found = []
    for child in sorted(primary.parent.iterdir(), key=lambda c: c.name):
        if (child != primary and child.name.startswith("target")
                and not child.is_symlink() and child.is_dir()):
            found.append(child)
    return found


def worktree_targets(repo):
    """Targets of linked worktrees, read from plain git metadata files."""
    git = repo / ".git"
    if git.is_symlink() or not git.is_dir():
        return []
    found = []
    for meta in sorted((git / "worktrees").iterdir()):
        try:
            lines = (meta / "gitdir").read_text().splitlines()
        except (OSError, ValueError):  # ValueError: undecodable path bytes
            continue
        if not lines or not lines[0].strip():
            continue
        target = Path(lines[0].strip()).parent / "target"
        if not target.is_symlink() and target.is_dir():
            found.append(target)
    return found


def discover_targets(primary_target=None, tmp_root=Path("/tmp")):
    targets = [Path(primary_target)] if primary_target is not None else []

    def tmp_targets():
        # No recursive scan, no arbitrary home directories, no "old implies junk".
        # For old temporary checkouts only their tagged target/debug caches qualify.
        found = []
        for child in tmp_root.iterdir():
            if (not re.fullmatch(r"kage-[A-Za-z0-9_-]+", child.name)
                    or child.is_symlink() or not child.is_dir()):
                continue
            if (child / "CACHEDIR.TAG").is_file():
                found.append(child)
            elif (child / "Cargo.toml").is_file() and (child / "target/CACHEDIR.TAG").is_file():
                found.append(child / "target")
        return found

    sources = [tmp_targets]
    if primary_target is not None:
        primary = Path(primary_target)
        # Untagged candidates are listed too; clean_target preserves them with a reason.
        sources = [lambda: sibling_targets(primary),
                   lambda: worktree_targets(primary.parent), tmp_targets]
    for source in sources:
        try:
            targets.extend(source())
        except OSError:
            pass  # One unreadable source must not hide the others.
    return list(dict.fromkeys(targets))[:MAX_TARGETS]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--primary-target", type=Path)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    try:
        targets = discover_targets(args.primary_target) if sys.platform == "linux" else []
        result = run_cleanup(targets, apply=args.apply)
    except (OSError, Preserve) as e:
        result = {"removed_bytes": 0, "entries": [{"status": "preserved", "reason": str(e)}]}
    print(json.dumps(result, ensure_ascii=False))


if __name__ == "__main__":
    main()
