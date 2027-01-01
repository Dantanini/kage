"""Tests for conductor memory layer — Phase 0 of kage v2.

The conductor needs broader awareness of notes-repo's knowledge base,
beyond just kage-memory/. This includes:
- INDEX.md (global index — what's in the knowledge base)
- log.md (recent operations — what happened lately)
"""

from pathlib import Path

from memory import MemoryStore


def _make_journal(tmp_path: Path) -> Path:
    """Create a minimal notes-repo structure with INDEX.md and log.md."""
    journal = tmp_path / "journal"
    journal.mkdir()

    # Standard kage-memory (existing behavior)
    mem_dir = journal / "memory" / "kage-memory"
    mem_dir.mkdir(parents=True)
    (mem_dir / "active-tasks.md").write_text(
        "---\ntitle: Active Tasks\ntags: [memory]\nupdated: 2026-04-07\n---\n\n"
        "## PR Status\n\n- PR #75 open (pending v2)\n",
        encoding="utf-8",
    )

    # INDEX.md at repo root
    (journal / "INDEX.md").write_text(
        "# notes-repo index\n\n"
        "## Projects\n"
        "| projects/sample-roadmap.md | kage v2 plan |\n"
        "| projects/sample-game-design.md | game design |\n\n"
        "## Wiki\n"
        "| wiki/concepts/sample-principle.md | core philosophy |\n",
        encoding="utf-8",
    )

    # log.md at repo root (append-only, newest at bottom)
    (journal / "log.md").write_text(
        "# Operation Log\n\n"
        "## [2026-01-05] docs | sample restructure plan\n"
        "## [2026-01-05] docs | reading notes\n"
        "## [2026-01-06] refactor | step 0 cleanup\n"
        "## [2026-01-06] refactor | step 1 index\n"
        "## [2026-01-06] refactor | step 2 merge unification\n"
        "## [2026-01-06] refactor | step 3 layout\n"
        "## [2026-01-06] feat | step 4 automation\n",
        encoding="utf-8",
    )

    return journal


def test_read_global_context_includes_index(tmp_path):
    """Global context should include INDEX.md content."""
    journal = _make_journal(tmp_path)
    store = MemoryStore(base_dir=str(journal))
    ctx = store.read_global_context()
    assert "sample-roadmap" in ctx
    assert "sample-principle" in ctx


def test_read_global_context_includes_recent_log(tmp_path):
    """Global context should include recent log entries."""
    journal = _make_journal(tmp_path)
    store = MemoryStore(base_dir=str(journal))
    ctx = store.read_global_context()
    assert "step 4 automation" in ctx


def test_read_global_context_limits_log_lines(tmp_path):
    """Log should be truncated to max_log_lines."""
    journal = _make_journal(tmp_path)
    store = MemoryStore(base_dir=str(journal))
    ctx = store.read_global_context(max_log_lines=3)
    # Should have the 3 most recent entries
    assert "step 4 automation" in ctx
    assert "step 3 layout" in ctx
    assert "step 2 merge" in ctx
    # Should NOT have older entries
    assert "reading notes" not in ctx


def test_read_global_context_missing_files(tmp_path):
    """Should return empty string if INDEX.md and log.md don't exist."""
    journal = tmp_path / "empty-journal"
    journal.mkdir()
    (journal / "memory").mkdir()
    store = MemoryStore(base_dir=str(journal))
    ctx = store.read_global_context()
    assert ctx == ""


def test_build_context_prefix_includes_global(tmp_path):
    """build_context_prefix should include both kage-memory and global context."""
    journal = _make_journal(tmp_path)
    store = MemoryStore(base_dir=str(journal))
    prefix = store.build_context_prefix()
    # Should have kage-memory content
    assert "PR #75" in prefix
    # Should have global context
    assert "sample-roadmap" in prefix
