#!/usr/bin/env python3
"""privacy_gate.py — refuse to publish personal identifiers.

Usage: privacy_gate.py [--base origin/develop] [--repo DIR] [--data-dir DIR]
                       [-- <gh pr create args...>]

Scans, before anything is pushed or a PR is opened:
  a. lines added by `git diff <base>...HEAD`, and lines added by each commit in
     `<base>..HEAD` (a later commit removing them does not unpublish them)
  b. commit messages of `git log <base>..HEAD`
  c. names of the files those commits touch, and the branch name
  d. the caller-supplied PR title/body (from the gh args after `--`); a body
     that cannot be read here (stdin, a missing file) is refused

Terms come from the data dir (never from the repo), read at run time:
  1. member display names in config.yaml
  2. account ids (9+ digits) that are the value of a chat_id / user_id key
  3. <data_dir>/privacy-terms.txt, one term per line (# comments, blanks and
     terms shorter than 2 characters are ignored)

Exit codes: 0 clean (or no term list available), 2 at least one hit.
The matched text is never printed — only `<location>: <category>`.
"""

import argparse
import importlib.util
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

MIN_ID_DIGITS = 9
MIN_TERM_LEN = 2

_pr_body = None


def _load_pr_body():
    global _pr_body
    if _pr_body is None:
        spec = importlib.util.spec_from_file_location(
            "pr_body", Path(__file__).resolve().parent / "pr_body.py"
        )
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        _pr_body = mod
    return _pr_body


@dataclass(frozen=True)
class Term:
    kind: str  # "member name" | "account id" | "listed term"
    text: str


def resolve_data_dir(arg: str | None = None) -> str:
    return arg or os.environ.get("KAGE_V3_DATA_DIR") or os.path.expanduser("~/kage-data")


# A key ending in chat_id / user_id (or the plural), followed by an integer or
# an inline `[...]` list. No line anchor: the key may sit inside an inline
# `{ ... }` mapping, and one line may hold several of them.
_ID_KEY = re.compile(
    r"(?:chat_id|user_id)s?[\"']?\s*:\s*(?:\[([^\]]*)\]|[\"']?-?(\d+))?"
)
_LIST_ITEM = re.compile(r"\s*-\s*[\"']?-?(\d+)[\"']?\s*$")


def config_ids(raw: str) -> set[str]:
    """Digits of every id held by a chat_id / user_id key, in any YAML layout.

    Covers `key: N`, quoted keys and values, inline mappings, inline lists and
    block lists (`key:` followed by `- N` lines). Regex-based on purpose: this
    script must run with the standard library only.
    """
    ids: set[str] = set()
    in_block_list = False
    for line in raw.splitlines():
        line = line.split("#", 1)[0]
        if in_block_list:
            item = _LIST_ITEM.match(line)
            if item:
                ids.add(item.group(1))
                continue
            if not line.strip():
                continue
            in_block_list = False
        for m in _ID_KEY.finditer(line):
            if m.group(1) is not None:
                ids.update(re.findall(r"-?(\d+)", m.group(1)))
            elif m.group(2) is not None:
                ids.add(m.group(2))
            elif not line[m.end():].strip():
                in_block_list = True  # `key:` alone: its items are on the next lines
    return ids


def load_terms(data_dir: str) -> list[Term]:
    """Collect terms from the data dir. Missing files simply yield nothing."""
    terms: list[Term] = []
    for name in _load_pr_body()._configured_names(data_dir):
        terms.append(Term("member name", name))

    try:
        raw = Path(data_dir, "config.yaml").read_text(encoding="utf-8")
    except OSError:
        raw = ""
    for i in sorted(config_ids(raw)):
        if len(i) >= MIN_ID_DIGITS:
            terms.append(Term("account id", i))

    try:
        listed = Path(data_dir, "privacy-terms.txt").read_text(encoding="utf-8")
    except OSError:
        listed = ""
    for line in listed.splitlines():
        line = line.strip()
        if not line or line.startswith("#") or len(line) < MIN_TERM_LEN:
            continue
        terms.append(Term("listed term", line))
    return terms


def compile_matchers(terms: list[Term]) -> list[tuple[str, "re.Pattern[str]"]]:
    out = []
    for t in terms:
        esc = re.escape(t.text)
        if t.kind == "account id":
            pat = re.compile(rf"(?<!\d){esc}(?!\d)")
        elif t.text.isascii():
            pat = re.compile(rf"(?<![A-Za-z0-9_]){esc}(?![A-Za-z0-9_])", re.IGNORECASE)
        else:
            pat = re.compile(esc)
        out.append((t.kind, pat))
    return out


def find_hits(text: str, matchers) -> list[str]:
    """Categories (deduplicated, in matcher order) that match `text`."""
    seen: list[str] = []
    for kind, pat in matchers:
        if pat.search(text) and kind not in seen:
            seen.append(kind)
    return seen


_HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")


UNKNOWN_FILE = "(unknown file)"


def _header_path(header: str) -> str | None:
    """Path from a `+++ ` diff header; git quotes names with special characters."""
    p = header.split("\t")[0] if not header.startswith('"') else header
    if p.startswith('"') and p.endswith('"') and len(p) >= 2:
        p = p[1:-1].replace('\\"', '"').replace("\\\\", "\\")
    return p[2:] if p.startswith("b/") else None


def parse_diff(diff: str) -> list[tuple[str, int, str]]:
    """Added lines of a `--unified=0` diff as (path, new line number, text).

    A `+` line counts whenever it sits inside a hunk, so a file whose header
    could not be parsed is still scanned (reported under UNKNOWN_FILE).
    """
    out = []
    path = None
    lineno = 0
    in_hunk = False  # "+++ " is a file header only before the first hunk
    for line in diff.splitlines():
        if line.startswith("diff --git "):
            in_hunk = False
            path = None
            continue
        if not in_hunk and line.startswith("+++ "):
            path = _header_path(line[4:])
            continue
        m = _HUNK.match(line)
        if m:
            in_hunk = True
            lineno = int(m.group(1))
            continue
        if in_hunk and line.startswith("+"):
            out.append((path or UNKNOWN_FILE, lineno, line[1:]))
            lineno += 1
    return out


# `gh pr create` short flags that take a value, so `-dt X` and `-bX` parse.
_GH_VALUE_SHORT = frozenset("aBbFHlmprTtR")
_GH_LONG = {"--title": "t", "--body": "b", "--body-file": "F"}
STDIN_BODY = "body from stdin cannot be checked"
UNREADABLE_BODY = "body file could not be read"


def parse_gh_args(args: list[str]) -> tuple[str | None, str | None, list[str]]:
    """Extract (title, body, problems) from gh pr create args.

    `problems` lists body sources that cannot be checked (stdin, an unreadable
    file); the caller refuses on any of them. gh lets --body-file override
    --body, so every body source is collected.
    """
    title = None
    bodies: list[str] = []
    problems: list[str] = []

    def take(flag: str, value: str) -> None:
        nonlocal title
        if flag == "t":
            title = value
        elif flag == "b":
            bodies.append(value)
        elif flag == "F":
            if value == "-":
                problems.append(STDIN_BODY)
                return
            try:
                bodies.append(Path(value).read_text(encoding="utf-8", errors="replace"))
            except OSError:
                problems.append(UNREADABLE_BODY)

    i = 0
    while i < len(args):
        a = args[i]
        nxt = args[i + 1] if i + 1 < len(args) else None
        if a.startswith("--"):
            name, eq, val = a.partition("=")
            flag = _GH_LONG.get(name)
            if flag and eq:
                take(flag, val)
            elif flag and nxt is not None:
                take(flag, nxt)
                i += 1
        elif a.startswith("-") and len(a) > 1:
            cluster = a[1:]
            for k, ch in enumerate(cluster):
                if ch not in _GH_VALUE_SHORT:
                    continue  # boolean short flag; keep walking the cluster
                rest = cluster[k + 1:]
                if rest:
                    take(ch, rest[1:] if rest.startswith("=") else rest)
                elif nxt is not None:
                    take(ch, nxt)
                    i += 1
                break
        i += 1
    return title, ("\n".join(bodies) if bodies else None), problems


def _git(repo: str, *args: str):
    return subprocess.run(
        ["git", "-C", repo, "-c", "core.quotepath=off", *args],
        capture_output=True, text=True, encoding="utf-8", errors="replace",
    )


WITHHELD_PATH = "(file name withheld)"


def scan(matchers, diff_lines, commits, title, body, data_dir=None, *,
         commit_lines=(), paths=(), branch=None, problems=()) -> list[tuple[str, str]]:
    """Return [(location, category), ...]. Never includes matched text.

    diff_lines: added lines of the final diff; commit_lines: added lines of each
    commit as (sha, path, lineno, text) — a line already reported from the final
    diff is not repeated. A path that itself contains a term is never echoed.
    """
    def shown(path: str) -> str:
        return WITHHELD_PATH if find_hits(path, matchers) else path

    hits: list[tuple[str, str]] = []
    final = {(path, text) for path, _lineno, text in diff_lines}
    for path, lineno, text in diff_lines:
        for cat in find_hits(text, matchers):
            hits.append((f"{shown(path)}:{lineno}", cat))
    for sha, path, lineno, text in commit_lines:
        if (path, text) in final:
            continue
        for cat in find_hits(text, matchers):
            hits.append((f"commit {sha} {shown(path)}:{lineno}", cat))
    for sha, msg in commits:
        for cat in find_hits(msg, matchers):
            hits.append((f"commit {sha}", cat))
    for path in sorted(set(paths)):
        for cat in find_hits(path, matchers):
            hits.append(("a changed file name", f"{cat} (file name)"))
    if branch:
        for cat in find_hits(branch, matchers):
            hits.append(("branch name", cat))
    for loc, text in (("PR title", title), ("PR body", body)):
        if not text:
            continue
        for cat in find_hits(text, matchers):
            hits.append((loc, cat))
        for label, _matches in _load_pr_body().scan_for_sensitive(text, data_dir):
            hits.append((loc, label))
    for problem in problems:
        hits.append(("PR body", problem))
    return hits


def read_commits(repo: str, base: str) -> list[tuple[str, str]]:
    """(short sha, message) of every commit in base..HEAD, oldest first."""
    r = _git(repo, "log", "--reverse", "--format=%h%x00%B%x01", f"{base}..HEAD")
    commits = []
    for rec in r.stdout.split("\x01"):
        rec = rec.strip("\n")
        if "\x00" in rec:
            sha, msg = rec.split("\x00", 1)
            commits.append((sha.strip(), msg))
    return commits


def read_commit_lines(repo: str, shas: list[str]) -> list[tuple[str, str, int, str]]:
    """Lines each commit adds, as (sha, path, lineno, text).

    Every commit in the range is pushed, so a term added in one commit and
    removed in a later one still gets published. One `git show` per commit keeps
    commits apart without an in-band separator. For a merge commit the remerge
    diff shows only what was changed by hand while merging, so lines that
    merely arrived from the base are not attributed to the branch.
    """
    out = []
    for sha in shas:
        r = _git(repo, "show", "--format=", "--no-color", "--no-ext-diff",
                 "--unified=0", "--diff-merges=remerge", sha)
        if r.returncode != 0:  # older git without remerge diffs
            r = _git(repo, "show", "--format=", "--no-color", "--no-ext-diff",
                     "--unified=0", sha)
        for path, lineno, text in parse_diff(r.stdout):
            out.append((sha, path, lineno, text))
    return out


def changed_paths(repo: str, base: str) -> set[str]:
    """Names of files touched by the final diff or by any commit in the range."""
    names: set[str] = set()
    for args in (("diff", "--name-only", "-z", f"{base}...HEAD"),
                 ("log", "--format=", "--name-only", "-z", f"{base}..HEAD")):
        for name in _git(repo, *args).stdout.split("\x00"):
            name = name.strip("\n")
            if name:
                names.add(name)
    return names


def current_branch(repo: str) -> str | None:
    r = _git(repo, "rev-parse", "--abbrev-ref", "HEAD")
    name = r.stdout.strip()
    return name if r.returncode == 0 and name and name != "HEAD" else None


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    gh_args: list[str] = []
    if "--" in argv:
        k = argv.index("--")
        argv, gh_args = argv[:k], argv[k + 1:]
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--base", default="origin/develop")
    ap.add_argument("--repo", default=".")
    ap.add_argument("--data-dir", default=None)
    ap.add_argument("--branch", default=None,
                    help="branch name that will be pushed (default: current branch)")
    ap.add_argument("--require-scan", action="store_true", help="refuse incomplete live PR scans")
    ns = ap.parse_args(argv)

    data_dir = resolve_data_dir(ns.data_dir)
    terms = load_terms(data_dir)
    if ns.require_scan:
        kinds = {t.kind for t in terms}
        if "listed term" not in kinds or not kinds.intersection({"member name", "account id"}):
            print("privacy gate: external identifiers and a privacy term list are required", file=sys.stderr)
            return 2
        if _git(ns.repo, "merge-base", ns.base, "HEAD").returncode != 0:
            print("privacy gate: missing base or unrelated branch", file=sys.stderr)
            return 2
    if not terms:
        print(f"privacy gate: no term list found under {data_dir}; skipped", file=sys.stderr)
        return 0
    matchers = compile_matchers(terms)
    for kind, expr in _load_pr_body().SENSITIVE_PATTERNS.items():
        if kind.endswith(("_token", "_key")):
            matchers.append((kind, re.compile(expr, re.IGNORECASE)))

    diff_lines: list[tuple[str, int, str]] = []
    commits: list[tuple[str, str]] = []
    commit_lines: list[tuple[str, str, int, str]] = []
    paths: set[str] = set()
    if _git(ns.repo, "rev-parse", "--verify", "-q", ns.base).returncode == 0:
        d = _git(ns.repo, "diff", "--unified=0", "--no-color", "--no-ext-diff", f"{ns.base}...HEAD")
        diff_lines = parse_diff(d.stdout)
        commits = read_commits(ns.repo, ns.base)
        commit_lines = read_commit_lines(ns.repo, [sha for sha, _msg in commits])
        paths = changed_paths(ns.repo, ns.base)
    else:
        print(f"privacy gate: warning: base {ns.base} not found; "
              "skipping diff and commit scan", file=sys.stderr)

    title, body, problems = parse_gh_args(gh_args)
    hits = scan(matchers, diff_lines, commits, title, body, data_dir,
                commit_lines=commit_lines, paths=paths,
                branch=ns.branch or current_branch(ns.repo), problems=problems)
    if not hits:
        return 0
    for loc, cat in hits:
        print(f"{loc}: {cat}", file=sys.stderr)
    print("privacy gate: refused. Describe behaviour only; use invented names and "
          "ids in tests. A `commit <sha> ...` location means that commit itself "
          "carries the term: squash it away or move the work to a fresh branch "
          "before pushing. Pass the PR body with --body or a file, not stdin. "
          "If this is a false positive, edit the term list in the data dir "
          "(privacy-terms.txt).", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
