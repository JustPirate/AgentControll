"""SQLite & Antigravity profile/host fixture builders for E2E tests."""

from __future__ import annotations

import json
import os
import sqlite3
from pathlib import Path
from typing import Iterable, Mapping, Sequence

FORBIDDEN_PROFILE_FILES: tuple[str, ...] = (
    "antigravity-oauth-token",
    "settings.json",
    "history.jsonl",
    "jetski_state.pbtxt",
    "jetbox_summaries_proto.pb",
    "installation_id",
    "cache/blob.bin",
    "implicit/state.dat",
    "log/agy.log",
    "crashes/crash.dmp",
    "presence/state.json",
)


def _to_file_uri(path: str | Path) -> str:
    p = str(path)
    if p.startswith("file://"):
        return p
    return f"file://{p}"


def _ensure_summaries_schema(conn: sqlite3.Connection, *, include_fts: bool = True) -> None:
    conn.execute(
        """
        CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            preview TEXT NOT NULL DEFAULT '',
            step_count INTEGER NOT NULL DEFAULT 0,
            last_modified_time TEXT NOT NULL,
            workspace_uris TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT '',
            project_id TEXT NOT NULL DEFAULT '',
            agent_name TEXT NOT NULL DEFAULT '',
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0,
            battle_id TEXT NOT NULL DEFAULT '',
            winning_conversation_id TEXT NOT NULL DEFAULT '',
            not_fully_idle INTEGER NOT NULL DEFAULT 0,
            killed INTEGER NOT NULL DEFAULT 0,
            last_user_input_time TEXT NOT NULL DEFAULT '',
            last_user_input_step_index INTEGER NOT NULL DEFAULT -1,
            app_data_dir TEXT NOT NULL DEFAULT '',
            raw_summary BLOB,
            group_id TEXT NOT NULL DEFAULT ''
        )
        """
    )
    conn.execute(
        """
        CREATE TABLE IF NOT EXISTS conversation_parents (
            conversation_id TEXT PRIMARY KEY,
            parent_id TEXT NOT NULL
        ) WITHOUT ROWID
        """
    )
    if include_fts:
        conn.execute(
            """
            CREATE VIRTUAL TABLE IF NOT EXISTS conversations_fts USING fts5(
                conversation_id UNINDEXED,
                chunk_index UNINDEXED,
                chunk_first_step UNINDEXED,
                chunk_last_step UNINDEXED,
                last_modified_time UNINDEXED,
                step_count UNINDEXED,
                last_step_created_at UNINDEXED,
                archived UNINDEXED,
                user_step_byte_offsets UNINDEXED,
                agent_step_byte_offsets UNINDEXED,
                title,
                workspace,
                project,
                user_body,
                agent_body,
                tokenize = 'unicode61 remove_diacritics 2',
                prefix = '1 2 3'
            )
            """
        )


def create_conversation_db(
    gemini_dir: str | Path,
    cid: str,
    *,
    title: str = "Test Conversation",
    preview: str = "Initial preview",
    step_count: int | None = None,
    last_modified_time: str = "2026-11-24T12:00:00Z",
    workspace_path: str | Path | None = None,
    turns: Sequence[tuple[str, str]] | None = None,
    include_fts: bool = True,
    parent_id: str | None = None,
    brain_files: Mapping[str, str | bytes] | None = None,
    annotation_text: str | None = None,
    wal_mode: bool = True,
) -> Path:
    """Seed a realistic Antigravity conversation in `gemini_dir`."""
    gdir = Path(gemini_dir)
    conv_dir = gdir / "conversations"
    conv_dir.mkdir(parents=True, exist_ok=True)
    db_path = conv_dir / f"{cid}.db"

    if turns is None:
        turns = [
            ("How does auth isolation work?", "Each profile keeps its own OAuth token."),
            ("Can we copy chat history safely?", "Yes, only allowlisted files are copied."),
        ]
    computed_steps = step_count if step_count is not None else max(1, len(turns) * 2)

    # 1. Trajectory DB: conversations/<cid>.db
    c_conn = sqlite3.connect(str(db_path))
    try:
        if wal_mode:
            c_conn.execute("PRAGMA journal_mode=WAL")
        c_conn.execute(
            """
            CREATE TABLE IF NOT EXISTS trajectory_meta (
                trajectory_id TEXT PRIMARY KEY,
                cascade_id TEXT,
                trajectory_type INTEGER,
                source INTEGER
            )
            """
        )
        c_conn.execute(
            """
            CREATE TABLE IF NOT EXISTS steps (
                idx INTEGER PRIMARY KEY,
                step_type INTEGER NOT NULL DEFAULT 0,
                status INTEGER NOT NULL DEFAULT 0,
                has_subtrajectory INTEGER NOT NULL DEFAULT 0,
                metadata BLOB,
                error_details BLOB,
                permissions BLOB,
                task_details BLOB,
                render_info BLOB,
                step_payload BLOB,
                step_format INTEGER NOT NULL DEFAULT 0
            )
            """
        )
        c_conn.execute(
            "INSERT OR REPLACE INTO trajectory_meta (trajectory_id, cascade_id, trajectory_type, source) VALUES (?, ?, 1, 1)",
            (cid, cid),
        )
        for idx, (user_msg, agent_msg) in enumerate(turns):
            c_conn.execute(
                "INSERT OR REPLACE INTO steps (idx, step_type, status, step_payload) VALUES (?, 1, 1, ?)",
                (idx * 2, user_msg.encode("utf-8")),
            )
            c_conn.execute(
                "INSERT OR REPLACE INTO steps (idx, step_type, status, step_payload) VALUES (?, 2, 1, ?)",
                (idx * 2 + 1, agent_msg.encode("utf-8")),
            )
        c_conn.commit()
    finally:
        c_conn.close()

    # 2. Summaries DB: conversation_summaries.db
    sum_path = gdir / "conversation_summaries.db"
    s_conn = sqlite3.connect(str(sum_path))
    try:
        if wal_mode:
            s_conn.execute("PRAGMA journal_mode=WAL")
        _ensure_summaries_schema(s_conn, include_fts=include_fts)
        ws_uris = json.dumps([_to_file_uri(workspace_path)]) if workspace_path else "[]"
        s_conn.execute(
            """
            INSERT OR REPLACE INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, parent_conversation_id, last_user_input_time
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                cid,
                title,
                preview,
                computed_steps,
                last_modified_time,
                ws_uris,
                parent_id or "",
                last_modified_time,
            ),
        )
        if parent_id is not None:
            s_conn.execute(
                "INSERT OR REPLACE INTO conversation_parents (conversation_id, parent_id) VALUES (?, ?)",
                (cid, parent_id),
            )
        if include_fts:
            s_conn.execute("DELETE FROM conversations_fts WHERE conversation_id = ?", (cid,))
            ws_str = str(workspace_path) if workspace_path else ""
            for chunk_idx, (user_body, agent_body) in enumerate(turns):
                first_step = chunk_idx * 2
                last_step = chunk_idx * 2 + 1
                s_conn.execute(
                    """
                    INSERT INTO conversations_fts (
                        conversation_id, chunk_index, chunk_first_step, chunk_last_step,
                        last_modified_time, step_count, last_step_created_at, archived,
                        user_step_byte_offsets, agent_step_byte_offsets,
                        title, workspace, project, user_body, agent_body
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, 0, '[]', '[]', ?, ?, '', ?, ?)
                    """,
                    (
                        cid,
                        chunk_idx,
                        first_step,
                        last_step,
                        last_modified_time,
                        computed_steps,
                        last_modified_time,
                        title,
                        ws_str,
                        user_body,
                        agent_body,
                    ),
                )
        s_conn.commit()
    finally:
        s_conn.close()

    # 3. Optional brain/<cid>/
    if brain_files:
        bdir = gdir / "brain" / cid
        for rel_path, content in brain_files.items():
            target = bdir / rel_path
            target.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(content, bytes):
                target.write_bytes(content)
            else:
                target.write_text(content, encoding="utf-8")

    # 4. Optional annotations/<cid>.pbtxt
    if annotation_text is not None:
        adir = gdir / "annotations"
        adir.mkdir(parents=True, exist_ok=True)
        apath = adir / f"{cid}.pbtxt"
        apath.write_text(annotation_text, encoding="utf-8")
        os.chmod(apath, 0o600)

    return db_path


def create_minimal_non_fts_summary_db(
    gemini_dir: str | Path,
    cid: str,
    *,
    title: str = "Minimal Non-FTS Conversation",
    preview: str = "Summary without FTS",
    step_count: int = 3,
    last_modified_time: str = "2026-11-24T10:00:00Z",
    workspace_path: str | Path | None = None,
    brain_files: Mapping[str, str | bytes] | None = None,
) -> Path:
    """Create minimal `conversation_summaries.db` (no `conversations_fts`, no `conversation_parents`)."""
    gdir = Path(gemini_dir)
    conv_dir = gdir / "conversations"
    conv_dir.mkdir(parents=True, exist_ok=True)
    db_path = conv_dir / f"{cid}.db"

    c_conn = sqlite3.connect(str(db_path))
    try:
        c_conn.execute("CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY, role TEXT, content TEXT)")
        c_conn.execute("INSERT INTO messages (role, content) VALUES ('user', 'Fallback message')")
        c_conn.commit()
    finally:
        c_conn.close()

    sum_path = gdir / "conversation_summaries.db"
    s_conn = sqlite3.connect(str(sum_path))
    try:
        s_conn.execute(
            """
            CREATE TABLE IF NOT EXISTS conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                step_count INTEGER,
                last_modified_time TEXT,
                workspace_uris TEXT
            )
            """
        )
        ws_uris = json.dumps([_to_file_uri(workspace_path)]) if workspace_path else "[]"
        s_conn.execute(
            """
            INSERT OR REPLACE INTO conversation_summaries
            (conversation_id, title, preview, step_count, last_modified_time, workspace_uris)
            VALUES (?, ?, ?, ?, ?, ?)
            """,
            (cid, title, preview, step_count, last_modified_time, ws_uris),
        )
        s_conn.commit()
    finally:
        s_conn.close()

    if brain_files:
        bdir = gdir / "brain" / cid
        for rel_path, content in brain_files.items():
            target = bdir / rel_path
            target.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(content, bytes):
                target.write_bytes(content)
            else:
                target.write_text(content, encoding="utf-8")

    return db_path


def create_corrupted_conversation_db(
    gemini_dir: str | Path,
    cid: str,
    *,
    content: bytes = b"NOT-A-VALID-SQLITE-FILE",
    title: str = "Corrupted Conversation",
    include_summary_row: bool = True,
) -> Path:
    """Create a truncated/corrupted `conversations/<cid>.db`."""
    gdir = Path(gemini_dir)
    conv_dir = gdir / "conversations"
    conv_dir.mkdir(parents=True, exist_ok=True)
    db_path = conv_dir / f"{cid}.db"
    db_path.write_bytes(content)

    if include_summary_row:
        sum_path = gdir / "conversation_summaries.db"
        s_conn = sqlite3.connect(str(sum_path))
        try:
            _ensure_summaries_schema(s_conn, include_fts=True)
            s_conn.execute(
                """
                INSERT OR REPLACE INTO conversation_summaries (
                    conversation_id, title, preview, step_count, last_modified_time,
                    workspace_uris, last_user_input_time
                ) VALUES (?, ?, 'broken', 1, '2026-11-24T09:00:00Z', '[]', '2026-11-24T09:00:00Z')
                """,
                (cid, title),
            )
            s_conn.commit()
        finally:
            s_conn.close()
    return db_path


def create_symlink_smuggling_fixture(
    gemini_dir: str | Path,
    cid: str,
    secret_target: str | Path,
    *,
    symlink_brain: bool = True,
    symlink_annotations: bool = True,
    symlink_db: bool = False,
) -> None:
    """Plant symlinks pointing outside the profile to test symlink skipping/rejection."""
    gdir = Path(gemini_dir)
    target = Path(secret_target)

    if symlink_brain:
        bdir = gdir / "brain" / cid
        bdir.mkdir(parents=True, exist_ok=True)
        link = bdir / "smuggled_secret.txt"
        if link.exists() or link.is_symlink():
            link.unlink()
        os.symlink(target, link)

    if symlink_annotations:
        adir = gdir / "annotations"
        adir.mkdir(parents=True, exist_ok=True)
        alink = adir / f"{cid}.pbtxt"
        if alink.exists() or alink.is_symlink():
            alink.unlink()
        os.symlink(target, alink)

    if symlink_db:
        cdir = gdir / "conversations"
        cdir.mkdir(parents=True, exist_ok=True)
        dlink = cdir / f"{cid}.db"
        if dlink.exists() or dlink.is_symlink():
            dlink.unlink()
        os.symlink(target, dlink)


def seed_forbidden_profile_files(
    gemini_dir: str | Path,
    *,
    oauth_secret: str,
    extra_secret: str = "FORBIDDEN-SETTINGS-SECRET",
) -> None:
    """Populate non-allowlisted sensitive files that MUST NOT be copied cross-profile."""
    gdir = Path(gemini_dir)
    gdir.mkdir(parents=True, exist_ok=True)

    token_payload = json.dumps(
        {
            "token": {
                "access_token": oauth_secret,
                "token_type": "Bearer",
                "refresh_token": f"{oauth_secret}-refresh",
                "expiry": "2099-01-01T00:00:00Z",
            },
            "auth_method": "consumer",
        }
    )

    contents: dict[str, str] = {
        "antigravity-oauth-token": token_payload,
        "settings.json": json.dumps({"apiSecret": extra_secret}),
        "history.jsonl": json.dumps({"cmd": extra_secret}) + "\n",
        "jetski_state.pbtxt": f"secret: {extra_secret}\n",
        "jetbox_summaries_proto.pb": extra_secret,
        "installation_id": f"inst-{extra_secret}",
        "cache/blob.bin": extra_secret,
        "implicit/state.dat": extra_secret,
        "log/agy.log": f"token={oauth_secret}\n",
        "crashes/crash.dmp": extra_secret,
        "presence/state.json": json.dumps({"marker": extra_secret}),
    }
    for rel, data in contents.items():
        p = gdir / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(data, encoding="utf-8")
        if rel == "antigravity-oauth-token":
            os.chmod(p, 0o600)


class OpenWalWriter:
    """Holds uncheckpointed WAL frames in `-wal` while another process reads/copies DBs."""

    def __init__(self, db_path: str | Path) -> None:
        self.db_path = Path(db_path)
        self._pin_conn: sqlite3.Connection | None = None
        self._write_conn: sqlite3.Connection | None = None

    def __enter__(self) -> "OpenWalWriter":
        # Pin a read snapshot first so SQLite cannot checkpoint subsequent WAL commits.
        self._pin_conn = sqlite3.connect(str(self.db_path), isolation_level=None)
        self._pin_conn.execute("PRAGMA journal_mode=WAL")
        self._pin_conn.execute("BEGIN")
        self._pin_conn.execute("SELECT name FROM sqlite_master LIMIT 1").fetchall()

        self._write_conn = sqlite3.connect(str(self.db_path))
        self._write_conn.execute("PRAGMA journal_mode=WAL")
        self._write_conn.execute("PRAGMA wal_autocheckpoint=0")
        return self

    def execute_and_commit_to_wal(self, sql: str, params: Iterable[object] = ()) -> None:
        if self._write_conn is None:
            raise RuntimeError("OpenWalWriter not entered")
        self._write_conn.execute(sql, tuple(params))
        self._write_conn.commit()

    def wal_size(self) -> int:
        wal = Path(f"{self.db_path}-wal")
        return wal.stat().st_size if wal.exists() else 0

    def close(self) -> None:
        if self._write_conn is not None:
            try:
                self._write_conn.close()
            finally:
                self._write_conn = None
        if self._pin_conn is not None:
            try:
                self._pin_conn.execute("ROLLBACK")
            except sqlite3.Error:
                pass
            try:
                self._pin_conn.close()
            finally:
                self._pin_conn = None

    def __exit__(self, *_exc: object) -> None:
        self.close()
