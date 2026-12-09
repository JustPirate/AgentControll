"""Security, isolation, permission, and zero-leakage assertions for E2E tests."""

from __future__ import annotations

import os
import sqlite3
import stat
from pathlib import Path
from typing import Iterable, Sequence

from .fixtures import FORBIDDEN_PROFILE_FILES


def assert_mode(path: str | Path, expected_mode: int) -> None:
    p = Path(path)
    if not p.exists():
        raise AssertionError(f"Expected path to exist for mode check: {p}")
    actual = stat.S_IMODE(p.lstat().st_mode)
    if actual != expected_mode:
        raise AssertionError(
            f"Mode mismatch on {p}: expected {oct(expected_mode)}, got {oct(actual)}"
        )


def assert_no_secrets_in_tree(
    root_dir: str | Path,
    forbidden_secrets: Sequence[str],
    *,
    ignore_paths: Iterable[str | Path] = (),
) -> None:
    """Recursively scan all regular files in `root_dir` (and symlink targets text) for secrets."""
    root = Path(root_dir)
    if not root.exists():
        return
    ignored = {Path(p).resolve() for p in ignore_paths}
    secret_bytes = [s.encode("utf-8") for s in forbidden_secrets if s]
    if not secret_bytes:
        return

    for cur, dirs, files in os.walk(root, followlinks=False):
        cur_path = Path(cur)
        # Skip ignored directories
        kept_dirs = []
        for d in dirs:
            dp = cur_path / d
            if dp.is_symlink():
                target = os.readlink(dp)
                for sb in secret_bytes:
                    if sb.decode("utf-8", errors="ignore") in target:
                        raise AssertionError(f"Forbidden secret found in symlink target {dp} -> {target}")
                continue
            if dp.resolve() not in ignored:
                kept_dirs.append(d)
        dirs[:] = kept_dirs

        for f in files:
            fp = cur_path / f
            if fp.is_symlink():
                target = os.readlink(fp)
                for sb in secret_bytes:
                    if sb.decode("utf-8", errors="ignore") in target:
                        raise AssertionError(f"Forbidden secret found in symlink target {fp} -> {target}")
                continue
            if fp.resolve() in ignored:
                continue
            try:
                raw = fp.read_bytes()
            except OSError:
                continue
            for sb in secret_bytes:
                if sb in raw:
                    raise AssertionError(
                        f"Credential/secret leakage detected in {fp}: matched {sb!r}"
                    )


def assert_no_secrets_in_sqlite(db_path: str | Path, forbidden_secrets: Sequence[str]) -> None:
    """Scan main SQLite DB, `-wal`, `-shm`, and SQLite table contents for secret substrings."""
    p = Path(db_path)
    secret_bytes = [s.encode("utf-8") for s in forbidden_secrets if s]
    if not secret_bytes:
        return

    for suffix in ("", "-wal", "-shm"):
        candidate = Path(f"{p}{suffix}")
        if candidate.exists() and candidate.is_file():
            raw = candidate.read_bytes()
            for sb in secret_bytes:
                if sb in raw:
                    raise AssertionError(f"Secret {sb!r} leaked in SQLite file {candidate}")

    if p.exists():
        conn = sqlite3.connect(f"file:{p}?mode=ro", uri=True)
        try:
            tables = [
                row[0]
                for row in conn.execute(
                    "SELECT name FROM sqlite_master WHERE type='table'"
                ).fetchall()
            ]
            for tbl in tables:
                safe_tbl = tbl.replace('"', '""')
                for row in conn.execute(f'SELECT * FROM "{safe_tbl}"').fetchall():
                    row_str = repr(row)
                    for s in forbidden_secrets:
                        if s and s in row_str:
                            raise AssertionError(
                                f"Secret {s!r} leaked in table {tbl} of {p}"
                            )
        finally:
            conn.close()


def assert_no_cross_profile_symlinks(
    profile_dir: str | Path,
    forbidden_roots: Sequence[str | Path] = (),
) -> None:
    """Verify history dirs have zero symlinks and no symlink points to another profile/real home."""
    pdir = Path(profile_dir)
    if not pdir.exists():
        return
    resolved_forbidden = [Path(r).resolve() for r in forbidden_roots]
    history_subtrees = (
        pdir / ".gemini" / "antigravity-cli" / "conversations",
        pdir / ".gemini" / "antigravity-cli" / "brain",
        pdir / ".gemini" / "antigravity-cli" / "annotations",
        pdir / ".gemini" / "antigravity-cli" / "conversation_summaries.db",
    )
    for hp in history_subtrees:
        if hp.is_symlink():
            raise AssertionError(f"Cross-profile/history symlink forbidden at {hp}")
        if hp.is_dir():
            for cur, dirs, files in os.walk(hp, followlinks=False):
                for name in list(dirs) + list(files):
                    entry = Path(cur) / name
                    if entry.is_symlink():
                        raise AssertionError(
                            f"Symlink forbidden inside conversation history dir: {entry} -> {os.readlink(entry)}"
                        )

    for cur, dirs, files in os.walk(pdir, followlinks=False):
        for name in list(dirs) + list(files):
            entry = Path(cur) / name
            if entry.is_symlink():
                raw_target = os.readlink(entry)
                resolved_target = (
                    (entry.parent / raw_target).resolve()
                    if not os.path.isabs(raw_target)
                    else Path(raw_target).resolve()
                )
                for forb in resolved_forbidden:
                    if resolved_target == forb or forb in resolved_target.parents:
                        raise AssertionError(
                            f"Cross-profile/host symlink escape: {entry} -> {resolved_target} (inside {forb})"
                        )


def assert_allowlist_only_copied(
    target_gemini_dir: str | Path,
    cid: str,
    *,
    source_secrets: Sequence[str] = (),
    forbidden_relpaths: Sequence[str] = FORBIDDEN_PROFILE_FILES,
) -> None:
    """Verify only allowlisted artifacts were copied into target profile `.gemini/antigravity-cli`."""
    gdir = Path(target_gemini_dir)
    assert (gdir / "conversations" / f"{cid}.db").is_file(), f"Missing copied {cid}.db in {gdir}"
    assert (gdir / "conversation_summaries.db").is_file(), f"Missing conversation_summaries.db in {gdir}"

    for rel in forbidden_relpaths:
        p = gdir / rel
        if rel == "antigravity-oauth-token":
            if p.is_symlink():
                raise AssertionError(
                    f"Symlink forbidden for {rel} in target {gdir}: {p} -> {os.readlink(p)}"
                )
            continue
        if p.exists() or p.is_symlink():
            raise AssertionError(f"Forbidden non-allowlisted file {rel} appeared in target {gdir}")

    assert_no_secrets_in_tree(gdir, list(source_secrets))


def snapshot_host_paths() -> dict[str, tuple[float, int] | None]:
    """Capture mtime/size of real host ~/.config/agentcontrol and ~/.local/share/agentcontrol."""
    real_home = Path.home()
    candidates = [
        real_home / ".config" / "agentcontrol" / "accounts.db",
        real_home / ".local" / "share" / "agentcontrol" / "events.db",
        real_home / ".local" / "share" / "agentcontrol" / "accounts.db",
    ]
    snap: dict[str, tuple[float, int] | None] = {}
    for c in candidates:
        if c.exists():
            st = c.stat()
            snap[str(c)] = (st.st_mtime, st.st_size)
        else:
            snap[str(c)] = None
    return snap


def assert_real_host_untouched(before: dict[str, tuple[float, int] | None]) -> None:
    after = snapshot_host_paths()
    if before != after:
        raise AssertionError(f"Real host AgentControll state mutated!\nBefore: {before}\nAfter:  {after}")
