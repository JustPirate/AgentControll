"""Fake `agy` and `claude` executable generators & log readers for E2E tests."""

from __future__ import annotations

import json
import os
import time
from pathlib import Path
from typing import Any

_FAKE_AGY_SCRIPT = r"""#!/usr/bin/env python3
import json
import os
import signal
import sqlite3
import sys
import time
from pathlib import Path

running = True

def handle_sig(_signum, _frame):
    global running
    running = False

signal.signal(signal.SIGTERM, handle_sig)
signal.signal(signal.SIGINT, handle_sig)

home = Path(os.environ.get("HOME", ""))
gdir = home / ".gemini" / "antigravity-cli"
token_path = gdir / "antigravity-oauth-token"
token_text = token_path.read_text(encoding="utf-8", errors="replace") if token_path.exists() else None

args = sys.argv[1:]
cid = None
for i, a in enumerate(args):
    if a == "--conversation" and i + 1 < len(args):
        cid = args[i + 1]
    elif a.startswith("--conversation="):
        cid = a.split("=", 1)[1]

conv_db_exists = False
conv_db_valid_sqlite = False
summaries_has_cid = False
brain_files = []
annotations_exists = False
gemini_entries = []

if gdir.exists():
    for root, dirs, files in os.walk(gdir, followlinks=False):
        rel_root = os.path.relpath(root, gdir)
        for d in sorted(dirs):
            p = Path(root) / d
            gemini_entries.append({
                "path": d if rel_root == "." else f"{rel_root}/{d}",
                "is_symlink": p.is_symlink(),
                "type": "dir",
            })
        for f in sorted(files):
            p = Path(root) / f
            gemini_entries.append({
                "path": f if rel_root == "." else f"{rel_root}/{f}",
                "is_symlink": p.is_symlink(),
                "type": "file",
            })

if cid:
    cdb = gdir / "conversations" / f"{cid}.db"
    conv_db_exists = cdb.exists()
    if conv_db_exists:
        try:
            raw = cdb.read_bytes()
            conv_db_valid_sqlite = len(raw) >= 100 and raw.startswith(b"SQLite format 3\x00")
        except OSError:
            conv_db_valid_sqlite = False
    sdb = gdir / "conversation_summaries.db"
    if sdb.exists():
        try:
            conn = sqlite3.connect(f"file:{sdb}?mode=ro", uri=True)
            row = conn.execute(
                "SELECT conversation_id FROM conversation_summaries WHERE conversation_id = ?",
                (cid,),
            ).fetchone()
            summaries_has_cid = row is not None
            conn.close()
        except sqlite3.Error:
            summaries_has_cid = False
    bdir = gdir / "brain" / cid
    if bdir.exists():
        for root, _dirs, files in os.walk(bdir, followlinks=False):
            for f in sorted(files):
                p = Path(root) / f
                brain_files.append({
                    "rel": os.path.relpath(p, bdir),
                    "is_symlink": p.is_symlink(),
                })
    apath = gdir / "annotations" / f"{cid}.pbtxt"
    annotations_exists = apath.exists()

record = {
    "pid": os.getpid(),
    "timestamp": time.time(),
    "home": str(home),
    "pwd": os.getcwd(),
    "args": args,
    "conversation_id": cid,
    "token_path_exists": token_path.exists(),
    "token_text": token_text,
    "agentcontrol_account_id": os.environ.get("AGENTCONTROL_ACCOUNT_ID"),
    "antigravity_account_id": os.environ.get("ANTIGRAVITY_ACCOUNT_ID"),
    "dbus_session_bus_address": os.environ.get("DBUS_SESSION_BUS_ADDRESS"),
    "gemini_api_key": os.environ.get("GEMINI_API_KEY"),
    "google_api_key": os.environ.get("GOOGLE_API_KEY"),
    "google_application_credentials": os.environ.get("GOOGLE_APPLICATION_CREDENTIALS"),
    "google_genai_use_vertexai": os.environ.get("GOOGLE_GENAI_USE_VERTEXAI"),
    "google_cloud_access_token": os.environ.get("GOOGLE_CLOUD_ACCESS_TOKEN"),
    "xdg_config_home": os.environ.get("XDG_CONFIG_HOME"),
    "conv_db_exists": conv_db_exists,
    "conv_db_valid_sqlite": conv_db_valid_sqlite,
    "summaries_has_cid": summaries_has_cid,
    "brain_files": brain_files,
    "annotations_exists": annotations_exists,
    "gemini_entries": gemini_entries,
}

log_dir = Path(os.environ.get("AC_E2E_LOG_DIR", "/tmp"))
log_dir.mkdir(parents=True, exist_ok=True)
seq_file = log_dir / f"agy_{int(time.time() * 1000000)}_{os.getpid()}.json"
tmp_file = log_dir / f".tmp_{os.getpid()}.json"
tmp_file.write_text(json.dumps(record, indent=2), encoding="utf-8")
tmp_file.replace(seq_file)

print(f"fake-agy ready pid={os.getpid()} account={record['agentcontrol_account_id']} cid={cid}", flush=True)

sleep_secs = float(os.environ.get("AC_E2E_SLEEP_SECS", "15"))
deadline = time.monotonic() + sleep_secs
while running and time.monotonic() < deadline:
    time.sleep(0.05)
"""

_FAKE_CLAUDE_SCRIPT = r"""#!/usr/bin/env python3
import json
import os
import signal
import sys
import time
from pathlib import Path

running = True

def handle_sig(_signum, _frame):
    global running
    running = False

signal.signal(signal.SIGTERM, handle_sig)
signal.signal(signal.SIGINT, handle_sig)

log_dir = Path(os.environ.get("AC_E2E_LOG_DIR", "/tmp"))
log_dir.mkdir(parents=True, exist_ok=True)
record = {
    "bin": "fake-claude",
    "pid": os.getpid(),
    "timestamp": time.time(),
    "home": os.environ.get("HOME"),
    "pwd": os.getcwd(),
    "args": sys.argv[1:],
    "agentcontrol_account_id": os.environ.get("AGENTCONTROL_ACCOUNT_ID"),
}
out = log_dir / f"claude_{int(time.time() * 1000000)}_{os.getpid()}.json"
out.write_text(json.dumps(record, indent=2), encoding="utf-8")
print("fake-claude ready", flush=True)
sleep_secs = float(os.environ.get("AC_E2E_SLEEP_SECS", "15"))
deadline = time.monotonic() + sleep_secs
while running and time.monotonic() < deadline:
    time.sleep(0.05)
"""


def install_fake_agy(bin_dir: str | Path) -> Path:
    bdir = Path(bin_dir)
    bdir.mkdir(parents=True, exist_ok=True)
    path = bdir / "fake-agy"
    path.write_text(_FAKE_AGY_SCRIPT, encoding="utf-8")
    os.chmod(path, 0o755)
    return path


def install_fake_claude(bin_dir: str | Path) -> Path:
    bdir = Path(bin_dir)
    bdir.mkdir(parents=True, exist_ok=True)
    path = bdir / "fake-claude"
    path.write_text(_FAKE_CLAUDE_SCRIPT, encoding="utf-8")
    os.chmod(path, 0o755)
    return path


def read_agy_logs(log_dir: str | Path) -> list[dict[str, Any]]:
    ldir = Path(log_dir)
    if not ldir.exists():
        return []
    files = sorted(
        (p for p in ldir.iterdir() if p.name.startswith("agy_") and p.suffix == ".json"),
        key=lambda p: p.name,
    )
    records: list[dict[str, Any]] = []
    for p in files:
        records.append(json.loads(p.read_text(encoding="utf-8")))
    records.sort(key=lambda r: r.get("timestamp", 0.0))
    return records


def wait_for_agy_logs(
    log_dir: str | Path,
    expected_count: int,
    *,
    timeout: float = 10.0,
) -> list[dict[str, Any]]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        logs = read_agy_logs(log_dir)
        if len(logs) >= expected_count:
            return logs
        time.sleep(0.05)
    logs = read_agy_logs(log_dir)
    raise AssertionError(
        f"Timed out waiting for {expected_count} fake-agy logs in {log_dir}; got {len(logs)}"
    )
