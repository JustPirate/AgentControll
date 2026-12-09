"""Tier 1 E2E Tests: Happy-path coverage across Features F1..F7 (35 tests)."""

from __future__ import annotations

import sqlite3
import sys
import unittest
from pathlib import Path

_E2E_DIR = Path(__file__).resolve().parent
if str(_E2E_DIR) not in sys.path:
    sys.path.insert(0, str(_E2E_DIR))

from harness import (
    OpenWalWriter,
    Sandbox,
    assert_allowlist_only_copied,
    assert_mode,
    assert_no_cross_profile_symlinks,
    assert_no_secrets_in_sqlite,
    assert_no_secrets_in_tree,
    assert_real_host_untouched,
    create_conversation_db,
    create_minimal_non_fts_summary_db,
    create_symlink_smuggling_fixture,
    seed_forbidden_profile_files,
    snapshot_host_paths,
)


def _parse_semver(ver: str) -> tuple[int, int, int]:
    core = ver.strip().lstrip("v").split("-", 1)[0].split("+", 1)[0]
    parts = core.split(".")
    return (int(parts[0]), int(parts[1]), int(parts[2]))


class Tier1Base(unittest.TestCase):
    def _make_sandbox(self, **kwargs: object) -> Sandbox:
        snap = snapshot_host_paths()
        sb = Sandbox(**kwargs)  # type: ignore[arg-type]
        self.addCleanup(lambda: assert_real_host_untouched(snap))
        self.addCleanup(sb.cleanup)
        return sb


class TestTier1F1Discovery(Tier1Base):
    """F1: Cross-account conversation discovery & filtering (5 tests)."""

    def test_f1_01_cli_conversation_list_discovers_host_and_multiple_profiles(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("Alpha Account")
        acct_b = sb.register_agy_account("Beta Account")

        create_conversation_db(
            sb.host_gemini_dir(),
            "cid-host-1",
            title="Host Auth Refactor",
            workspace_path=sb.default_ws,
        )
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-alpha-1",
            title="Alpha Feature",
            workspace_path=sb.default_ws,
        )
        create_conversation_db(
            sb.profile_gemini_dir(acct_b["account_id"]),
            "cid-beta-1",
            title="Beta Bugfix",
            workspace_path=sb.default_ws,
        )

        res = sb.cli_ok("conversation", "list")
        convs = {c["conversation_id"]: c for c in res["conversations"]}
        self.assertEqual(set(convs.keys()), {"cid-host-1", "cid-alpha-1", "cid-beta-1"})
        self.assertTrue(convs["cid-host-1"]["is_external"])
        self.assertFalse(convs["cid-alpha-1"]["is_external"])
        self.assertEqual(convs["cid-alpha-1"]["account_id"], acct_a["account_id"])
        self.assertEqual(convs["cid-alpha-1"].get("account_label"), "Alpha Account")
        self.assertEqual(convs["cid-beta-1"]["account_id"], acct_b["account_id"])
        self.assertEqual(convs["cid-beta-1"].get("account_label"), "Beta Account")

    def test_f1_02_cli_conversation_list_filter_by_account_id_and_label(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("WorkProfile")
        acct_b = sb.register_agy_account("PersonalProfile")

        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-work-1", title="Work Chat")
        create_conversation_db(sb.profile_gemini_dir(acct_b["account_id"]), "cid-pers-1", title="Personal Chat")
        create_conversation_db(sb.host_gemini_dir(), "cid-host-ignore", title="Host Chat")

        by_id = sb.cli_ok("conversation", "list", "--account", acct_a["account_id"])
        self.assertEqual([c["conversation_id"] for c in by_id["conversations"]], ["cid-work-1"])

        by_label = sb.cli_ok("conversation", "list", "--account", "PersonalProfile")
        self.assertEqual([c["conversation_id"] for c in by_label["conversations"]], ["cid-pers-1"])

    def test_f1_03_ipc_conversation_list_and_session_discover_parity(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("ParityAcct")
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-parity-1",
            title="Parity Title",
            step_count=7,
        )

        r_conv = sb.ipc_call("conversation.list", {"account_id": acct_a["account_id"]})
        self.assertTrue(r_conv["ok"], r_conv)
        c_list = r_conv["result"]["conversations"]
        self.assertEqual(len(c_list), 1)
        self.assertEqual(c_list[0]["conversation_id"], "cid-parity-1")
        self.assertEqual(c_list[0]["step_count"], 7)

        r_disc = sb.ipc_call("session.discover", {})
        self.assertTrue(r_disc["ok"], r_disc)
        d_ids = [c["conversation_id"] for c in r_disc["result"]["conversations"]]
        self.assertIn("cid-parity-1", d_ids)

    def test_f1_04_ws_read_token_lists_and_filters_conversations(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("WsListA")
        acct_b = sb.register_agy_account("WsListB")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-ws-a")
        create_conversation_db(sb.profile_gemini_dir(acct_b["account_id"]), "cid-ws-b")

        with sb.ws_connect(auth_mode="header", token=sb.READ_TOKEN) as ws:
            all_resp = ws.rpc("conversation.list")
            self.assertTrue(all_resp["ok"], all_resp)
            ids = {c["conversation_id"] for c in all_resp["result"]["conversations"]}
            self.assertEqual(ids, {"cid-ws-a", "cid-ws-b"})

            filt_resp = ws.rpc("conversation.list", {"account_id": "WsListB"})
            self.assertTrue(filt_resp["ok"], filt_resp)
            self.assertEqual(
                [c["conversation_id"] for c in filt_resp["result"]["conversations"]],
                ["cid-ws-b"],
            )

    def test_f1_05_cli_conversation_list_plain_output_contains_account_info(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("PlainLabel")
        create_conversation_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "cid-plain-1",
            title="Plain Output Title",
            step_count=4,
        )

        json_list = sb.cli_ok("conversation", "list")
        self.assertEqual(len(json_list["conversations"]), 1)
        self.assertEqual(json_list["conversations"][0].get("account_label"), "PlainLabel")
        self.assertEqual(json_list["conversations"][0].get("account_id"), acct["account_id"])

        proc = sb.run_cli("conversation", "list", "--plain", check=True)
        lines = [ln for ln in proc.stdout.strip().splitlines() if ln.strip()]
        self.assertEqual(len(lines), 1)
        cols = lines[0].split("\t")
        self.assertGreaterEqual(len(cols), 5)
        self.assertEqual(cols[0], "cid-plain-1")
        self.assertTrue(
            "PlainLabel" in cols[1] or acct["account_id"] in cols[1],
            f"Expected account label or account_id in source column, got {cols[1]!r}",
        )
        self.assertEqual(cols[2], "4")
        self.assertEqual(cols[-1], "Plain Output Title")


class TestTier1F2ShowHistory(Tier1Base):
    """F2: Read-only conversation history viewer (5 tests)."""

    def test_f2_01_cli_conversation_show_returns_ordered_fts_turns(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("ReaderA")
        turns = [
            ("First user prompt", "First agent answer"),
            ("Second user prompt", "Second agent answer"),
            ("Third user prompt", "Third agent answer"),
        ]
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-show-1",
            title="Show History Test",
            workspace_path=sb.default_ws,
            turns=turns,
        )

        hist = sb.cli_ok("conversation", "show", "cid-show-1", "--account", "ReaderA")
        self.assertEqual(hist["conversation_id"], "cid-show-1")
        self.assertEqual(hist["title"], "Show History Test")
        self.assertEqual(hist["source_account_id"], acct_a["account_id"])
        self.assertEqual(hist.get("source_account_label"), "ReaderA")
        self.assertFalse(hist["is_external"])
        self.assertEqual(len(hist["turns"]), 3)
        self.assertEqual(hist["turns"][0]["user_body"], "First user prompt")
        self.assertEqual(hist["turns"][0]["agent_body"], "First agent answer")
        self.assertEqual(hist["turns"][2]["user_body"], "Third user prompt")
        self.assertLessEqual(hist["turns"][0]["chunk_index"], hist["turns"][2]["chunk_index"])

    def test_f2_02_cli_conversation_show_limit_plain_and_aliases(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("AliasShow")
        create_conversation_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "cid-limit-1",
            title="Limit Title",
            turns=[("U1", "A1"), ("U2", "A2"), ("U3", "A3")],
        )

        limited = sb.cli_ok(
            "conversation", "show", "cid-limit-1", "--account", acct["account_id"], "--limit", "2"
        )
        self.assertEqual(len(limited["turns"]), 2)

        for alias in ("history", "view"):
            p = sb.run_cli("conversation", alias, "cid-limit-1", "--plain", check=True)
            self.assertIn("U1", p.stdout)
            self.assertIn("A1", p.stdout)

    def test_f2_03_ipc_conversation_show_aliases_get_and_history(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("IpcShow")
        create_conversation_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "cid-ipc-show",
            title="IPC Show",
            turns=[("Question Alpha", "Answer Alpha")],
        )

        r_show = sb.ipc_call("conversation.show", {"conversation_id": "cid-ipc-show"})
        r_get = sb.ipc_call("conversation.get", {"conversation_id": "cid-ipc-show"})
        r_hist = sb.ipc_call("conversation.history", {"conversation_id": "cid-ipc-show"})
        for r in (r_show, r_get, r_hist):
            self.assertTrue(r["ok"], r)
            self.assertEqual(r["result"]["conversation_id"], "cid-ipc-show")
            self.assertEqual(r["result"]["turns"][0]["user_body"], "Question Alpha")

    def test_f2_04_conversation_show_fallback_when_fts_table_absent(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("NonFtsAcct")
        create_minimal_non_fts_summary_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "cid-nofts-1",
            title="Non-FTS Title",
            preview="Fallback summary preview",
            brain_files={"summary.md": "Brain fallback content"},
        )

        hist = sb.cli_ok("conversation", "show", "cid-nofts-1", "--account", acct["account_id"])
        self.assertEqual(hist["conversation_id"], "cid-nofts-1")
        self.assertEqual(hist["title"], "Non-FTS Title")
        self.assertIsInstance(hist["turns"], list)

    def test_f2_05_conversation_show_host_external_is_read_only(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("ObserverB")
        create_conversation_db(
            sb.host_gemini_dir(),
            "cid-host-read",
            title="Host External Chat",
            turns=[("Host Q", "Host A")],
        )

        hist = sb.cli_ok("conversation", "show", "cid-host-read")
        self.assertTrue(hist["is_external"])
        self.assertIsNone(hist.get("source_account_id"))
        self.assertEqual(hist["turns"][0]["agent_body"], "Host A")
        # Read-only show must NOT copy data into any account profile.
        self.assertFalse((sb.profile_gemini_dir(acct["account_id"]) / "conversations" / "cid-host-read.db").exists())


class TestTier1F3AllowlistedCopy(Tier1Base):
    """F3: Allowlisted cross-account conversation copy/import (5 tests)."""

    def test_f3_01_cli_conversation_copy_profile_to_profile_allowlist(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("SourceA", access_token="TOK-SRC-A", seed_profile_token=True)
        acct_b = sb.register_agy_account("TargetB", access_token="TOK-TGT-B", seed_profile_token=True)
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        create_conversation_db(
            g_a,
            "cid-copy-1",
            title="Copyable Chat",
            turns=[("User asked X", "Agent replied Y")],
            parent_id="cid-parent-0",
            brain_files={"plan.md": "# Plan\nStep 1\n", "scratch/note.txt": "note data"},
            annotation_text='note: "keep"\n',
        )
        seed_forbidden_profile_files(g_a, oauth_secret="TOK-SRC-A", extra_secret="FORBIDDEN-A")

        res = sb.cli_ok(
            "conversation",
            "copy",
            "cid-copy-1",
            "--from",
            "SourceA",
            "--to",
            "TargetB",
        )
        self.assertEqual(res["conversation_id"], "cid-copy-1")
        self.assertEqual(res["target_account_id"], acct_b["account_id"])
        self.assertEqual(res["source_account_id"], acct_a["account_id"])
        self.assertFalse(res["source_is_external"])
        self.assertFalse(res["already_present"])
        self.assertEqual(res["copied_brain_files"], 2)
        self.assertTrue(res["copied_annotations"])

        assert_allowlist_only_copied(g_b, "cid-copy-1", source_secrets=["TOK-SRC-A", "FORBIDDEN-A"])
        self.assertEqual((g_b / "brain" / "cid-copy-1" / "scratch" / "note.txt").read_text(), "note data")
        self.assertIn("keep", (g_b / "annotations" / "cid-copy-1.pbtxt").read_text())

        # Target's own token must remain intact.
        self.assertIn("TOK-TGT-B", (g_b / "antigravity-oauth-token").read_text())

    def test_f3_02_cli_conversation_copy_host_to_profile(self) -> None:
        sb = self._make_sandbox()
        acct_b = sb.register_agy_account("TargetHostImport")
        create_conversation_db(
            sb.host_gemini_dir(),
            "cid-host-import",
            title="Host Imported",
            turns=[("Host turn", "Host reply")],
            brain_files={"artifact.md": "hello"},
        )

        res = sb.cli_ok("conversation", "copy", "cid-host-import", "--to", acct_b["account_id"])
        self.assertTrue(res["source_is_external"])
        self.assertIsNone(res.get("source_account_id"))
        self.assertEqual(res["target_account_id"], acct_b["account_id"])

        listed = sb.cli_ok("conversation", "list", "--account", acct_b["account_id"])
        self.assertEqual([c["conversation_id"] for c in listed["conversations"]], ["cid-host-import"])

    def test_f3_03_ipc_share_aliases_idempotent_and_overwrite(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("ShareSrc")
        acct_b = sb.register_agy_account("ShareDst")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        create_conversation_db(g_a, "cid-share-1", title="Original Title")

        r1 = sb.ipc_call(
            "conversation.share",
            {"conversation_id": "cid-share-1", "target_account_id": "ShareDst", "source_account_id": "ShareSrc"},
        )
        self.assertTrue(r1["ok"], r1)
        self.assertFalse(r1["result"]["already_present"])

        # Update source title, then copy with overwrite=False via alias conversation.copy
        conn = sqlite3.connect(str(g_a / "conversation_summaries.db"))
        conn.execute("UPDATE conversation_summaries SET title = 'Updated Title' WHERE conversation_id = 'cid-share-1'")
        conn.commit()
        conn.close()

        r2 = sb.ipc_call(
            "conversation.copy",
            {"conversation_id": "cid-share-1", "target_account_id": acct_b["account_id"], "overwrite": False},
        )
        self.assertTrue(r2["ok"], r2)
        self.assertTrue(r2["result"]["already_present"])

        # Overwrite=True via alias conversation.import updates target
        r3 = sb.ipc_call(
            "conversation.import",
            {
                "conversation_id": "cid-share-1",
                "target_account_id": acct_b["account_id"],
                "source_account_id": acct_a["account_id"],
                "overwrite": True,
            },
        )
        self.assertTrue(r3["ok"], r3)
        t_conn = sqlite3.connect(f"file:{g_b / 'conversation_summaries.db'}?mode=ro", uri=True)
        try:
            row = t_conn.execute(
                "SELECT title FROM conversation_summaries WHERE conversation_id = 'cid-share-1'"
            ).fetchone()
            self.assertEqual(row[0], "Updated Title")
        finally:
            t_conn.close()

    def test_f3_04_wal_safe_copy_captures_uncheckpointed_frames(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("WalSrc")
        acct_b = sb.register_agy_account("WalDst")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        cdb = create_conversation_db(
            g_a,
            "cid-wal-live",
            title="Before WAL",
            turns=[("Initial U", "Initial A")],
            wal_mode=True,
        )
        sum_db = g_a / "conversation_summaries.db"

        with OpenWalWriter(cdb) as c_wal, OpenWalWriter(sum_db) as s_wal:
            c_wal.execute_and_commit_to_wal(
                "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (99, 2, 1, ?)",
                (b"WAL-UNCHECKPOINTED-STEP",),
            )
            s_wal.execute_and_commit_to_wal(
                "UPDATE conversation_summaries SET title = 'Committed In WAL' WHERE conversation_id = 'cid-wal-live'"
            )
            self.assertGreater(c_wal.wal_size(), 0)
            self.assertGreater(s_wal.wal_size(), 0)

            sb.cli_ok("conversation", "copy", "cid-wal-live", "--from", "WalSrc", "--to", "WalDst")

        # Verify target B got the WAL-resident data via SQLite Backup API.
        dst_cdb = g_b / "conversations" / "cid-wal-live.db"
        conn_c = sqlite3.connect(f"file:{dst_cdb}?mode=ro", uri=True)
        try:
            step = conn_c.execute("SELECT step_payload FROM steps WHERE idx = 99").fetchone()
            self.assertIsNotNone(step)
            self.assertEqual(step[0], b"WAL-UNCHECKPOINTED-STEP")
        finally:
            conn_c.close()

        conn_s = sqlite3.connect(f"file:{g_b / 'conversation_summaries.db'}?mode=ro", uri=True)
        try:
            row = conn_s.execute(
                "SELECT title FROM conversation_summaries WHERE conversation_id = 'cid-wal-live'"
            ).fetchone()
            self.assertEqual(row[0], "Committed In WAL")
        finally:
            conn_s.close()

    def test_f3_05_copied_permissions_and_source_deletion_independence(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("PermSrc")
        acct_b = sb.register_agy_account("PermDst")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        create_conversation_db(
            g_a,
            "cid-perm-1",
            brain_files={"notes.md": "independent"},
            annotation_text="tag: perm\n",
        )
        sb.cli_ok("conversation", "copy", "cid-perm-1", "--from", "PermSrc", "--to", "PermDst")

        assert_mode(sb.profile_dir(acct_b["account_id"]), 0o700)
        assert_mode(g_b / "conversations" / "cid-perm-1.db", 0o600)
        assert_mode(g_b / "annotations" / "cid-perm-1.pbtxt", 0o600)
        assert_no_cross_profile_symlinks(sb.profile_dir(acct_b["account_id"]), [sb.profile_dir(acct_a["account_id"])])

        # Delete source conversation DB; target remains fully intact & readable.
        (g_a / "conversations" / "cid-perm-1.db").unlink()
        hist_b = sb.cli_ok("conversation", "show", "cid-perm-1", "--account", acct_b["account_id"])
        self.assertEqual(hist_b["conversation_id"], "cid-perm-1")


class TestTier1F4CrossAccountResume(Tier1Base):
    """F4: Cross-account session launch & resume (5 tests)."""

    def test_f4_01_cli_session_run_resumes_other_account_conversation(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("ResumeSrcA", access_token="TOK-RES-A")
        acct_b = sb.register_agy_account("ResumeTgtB", access_token="TOK-RES-B")
        ws = sb.create_workspace("proj-f4-01")

        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-resume-ab",
            title="Resume Across Accounts",
            workspace_path=ws,
            brain_files={"ctx.md": "important context"},
        )

        res = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Continue work",
            "--agent-type",
            "agy",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-resume-ab",
            "--from-account",
            "ResumeSrcA",
            "--working-dir",
            str(ws),
        )
        sid = res["session_id"]
        logs = sb.wait_for_agy_logs(1)
        log = logs[0]

        self.assertEqual(Path(log["home"]).resolve(), acct_b["profile_dir"].resolve())
        self.assertEqual(Path(log["pwd"]).resolve(), ws.resolve())
        self.assertIn("--conversation", log["args"])
        self.assertIn("cid-resume-ab", log["args"])
        self.assertIn("TOK-RES-B", log["token_text"])
        self.assertNotIn("TOK-RES-A", log["token_text"])
        self.assertTrue(log["conv_db_exists"])
        self.assertTrue(log["conv_db_valid_sqlite"])
        self.assertTrue(log["summaries_has_cid"])
        sb.cli_ok("session", "stop", sid)

    def test_f4_02_cli_session_create_then_start_auto_discovers_source(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("AutoDiscSrc", access_token="TOK-AD-A")
        acct_b = sb.register_agy_account("AutoDiscTgt", access_token="TOK-AD-B")
        ws = sb.create_workspace("proj-f4-02")

        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-autodisc-1",
            workspace_path=ws,
        )

        created = sb.cli_ok(
            "session",
            "create",
            "--task",
            "Auto discover source",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-autodisc-1",
            "--working-dir",
            str(ws),
        )
        sid = created["session_id"]
        sb.cli_ok("session", "start", sid)
        logs = sb.wait_for_agy_logs(1)
        self.assertEqual(logs[0]["conversation_id"], "cid-autodisc-1")
        self.assertTrue(logs[0]["conv_db_valid_sqlite"])
        self.assertIn("TOK-AD-B", logs[0]["token_text"])

    def test_f4_03_cli_session_run_resumes_host_external_conversation(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_b = sb.register_agy_account("HostImportTgt", access_token="TOK-HOST-B")
        ws = sb.create_workspace("proj-f4-03")
        create_conversation_db(sb.host_gemini_dir(), "cid-host-resume", workspace_path=ws)

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Resume host chat",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-host-resume",
            "--working-dir",
            str(ws),
        )
        logs = sb.wait_for_agy_logs(1)
        self.assertEqual(logs[0]["conversation_id"], "cid-host-resume")
        self.assertTrue(logs[0]["conv_db_valid_sqlite"])
        self.assertIn("TOK-HOST-B", logs[0]["token_text"])

    def test_f4_04_ipc_session_run_source_account_id_never_passed_as_agy_flag(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("IpcSrcA", access_token="TOK-IPCA")
        acct_b = sb.register_agy_account("IpcTgtB", access_token="TOK-IPCB")
        ws = sb.create_workspace("proj-f4-04")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-ipc-run", workspace_path=ws)

        resp = sb.ipc_call(
            "session.run",
            {
                "task_description": "Continue IPC",
                "agent_type": "agy",
                "account_id": acct_b["account_id"],
                "conversation_id": "cid-ipc-run",
                "source_account_id": "IpcSrcA",
                "working_dir": str(ws),
            },
        )
        self.assertTrue(resp["ok"], resp)
        logs = sb.wait_for_agy_logs(1)
        args_str = " ".join(logs[0]["args"])
        self.assertNotIn("--from-account", args_str)
        self.assertNotIn("source_account_id", args_str)
        self.assertIn("--conversation cid-ipc-run", args_str)
        self.assertEqual(Path(logs[0]["pwd"]).resolve(), ws.resolve())

    def test_f4_05_session_stop_and_resume_stays_on_target_account(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("SrcOnce", access_token="TOK-ONCE-A")
        acct_b = sb.register_agy_account("TgtOnce", access_token="TOK-ONCE-B")
        ws = sb.create_workspace("proj-f4-05")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-stop-res", workspace_path=ws)

        res = sb.cli_ok(
            "session",
            "run",
            "--task",
            "First run",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-stop-res",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        sid = res["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid, ["working"])

        sb.cli_ok("session", "stop", sid)
        sb.wait_for_session_state(sid, ["stopped"])

        sb.cli_ok("session", "resume", sid)
        logs = sb.wait_for_agy_logs(2)
        self.assertEqual(logs[1]["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(logs[1]["conversation_id"], "cid-stop-res")


class TestTier1F5HandoffAndSwitch(Tier1Base):
    """F5: Cross-account handoff & switch-account continuity (5 tests)."""

    def test_f5_01_switch_account_idle_rebinds_and_imports_on_start(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("IdleA", access_token="TOK-IDLE-A")
        acct_b = sb.register_agy_account("IdleB", access_token="TOK-IDLE-B")
        ws = sb.create_workspace("proj-f5-01")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-idle-sw", workspace_path=ws)

        created = sb.cli_ok(
            "session",
            "create",
            "--task",
            "Idle switch",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-idle-sw",
            "--working-dir",
            str(ws),
        )
        sid = created["session_id"]
        sw = sb.cli_ok("session", "switch-account", sid, acct_b["account_id"])
        self.assertEqual(sw["session_id"], sid)

        sb.cli_ok("session", "start", sid)
        logs = sb.wait_for_agy_logs(1)
        self.assertEqual(logs[0]["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(logs[0]["conversation_id"], "cid-idle-sw")
        self.assertTrue(logs[0]["conv_db_valid_sqlite"])
        self.assertIn("TOK-IDLE-B", logs[0]["token_text"])

    def test_f5_02_switch_account_active_hands_off_with_conversation(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("LiveA", access_token="TOK-LIVE-A")
        acct_b = sb.register_agy_account("LiveB", access_token="TOK-LIVE-B")
        ws = sb.create_workspace("proj-f5-02")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-live-sw", workspace_path=ws)

        r1 = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Active switch",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-live-sw",
            "--working-dir",
            str(ws),
        )
        sid_a = r1["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        sw = sb.cli_ok("session", "switch-account", sid_a, acct_b["account_id"])
        sid_b = sw["active_session_id"]
        self.assertNotEqual(sid_b, sid_a)

        logs = sb.wait_for_agy_logs(2)
        self.assertEqual(logs[1]["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(logs[1]["conversation_id"], "cid-live-sw")
        self.assertEqual(Path(logs[1]["pwd"]).resolve(), ws.resolve())
        self.assertIn("TOK-LIVE-B", logs[1]["token_text"])

        sb.wait_for_session_state(sid_a, ["handed_off"])
        sb.wait_for_session_state(sid_b, ["working"])

    def test_f5_03_session_handoff_explicit_target_updates_active_counts(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("HandA", access_token="TOK-HA")
        acct_b = sb.register_agy_account("HandB", access_token="TOK-HB")
        ws = sb.create_workspace("proj-f5-03")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-handoff-exp", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Handoff explicit",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-handoff-exp",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        ho = sb.cli_ok("session", "handoff", sid_a, "--account-id", acct_b["account_id"])
        sid_b = ho["successor_session_id"]
        sb.wait_for_agy_logs(2)
        sb.wait_for_session_state(sid_a, ["handed_off"])
        sb.wait_for_session_state(sid_b, ["working"])

        get_a = sb.cli_ok("account", "get", acct_a["account_id"])
        get_b = sb.cli_ok("account", "get", acct_b["account_id"])
        self.assertEqual(get_a["active_session_count"], 0)
        self.assertEqual(get_b["active_session_count"], 1)

    def test_f5_04_session_handoff_auto_selects_other_eligible_account(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("AutoHandA", access_token="TOK-AHA")
        acct_b = sb.register_agy_account("AutoHandB", access_token="TOK-AHB")
        ws = sb.create_workspace("proj-f5-04")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-auto-ho", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Auto handoff",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-auto-ho",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        ho = sb.cli_ok("session", "handoff", sid_a)
        sid_b = ho["successor_session_id"]
        logs = sb.wait_for_agy_logs(2)
        self.assertEqual(logs[1]["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(logs[1]["conversation_id"], "cid-auto-ho")
        sb.wait_for_session_state(sid_b, ["working"])

    def test_f5_05_ipc_account_switch_alias_preserves_conversation(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("AliasSwA", access_token="TOK-ASA")
        acct_b = sb.register_agy_account("AliasSwB", access_token="TOK-ASB")
        ws = sb.create_workspace("proj-f5-05")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-ipc-sw", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Alias switch",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-ipc-sw",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        resp = sb.ipc_call(
            "account.switch",
            {"session_id": sid_a, "target_account_id": acct_b["account_id"]},
        )
        self.assertTrue(resp["ok"], resp)
        logs = sb.wait_for_agy_logs(2)
        self.assertEqual(logs[1]["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(logs[1]["conversation_id"], "cid-ipc-sw")


class TestTier1F6CredentialIsolation(Tier1Base):
    """F6: Credential isolation, zero leakage & deletion independence (5 tests)."""

    def test_f6_01_zero_credential_leakage_across_profiles_after_copy_and_resume(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account(
            "IsoA", access_token="SECRET-ACCESS-ISO-A", refresh_token="SECRET-REFRESH-ISO-A", seed_profile_token=True
        )
        acct_b = sb.register_agy_account(
            "IsoB", access_token="SECRET-ACCESS-ISO-B", refresh_token="SECRET-REFRESH-ISO-B", seed_profile_token=True
        )
        ws = sb.create_workspace("proj-f6-01")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-iso-1", workspace_path=ws)

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Iso resume",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-iso-1",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        sb.wait_for_agy_logs(1)

        assert_no_secrets_in_tree(
            acct_b["profile_dir"],
            ["SECRET-ACCESS-ISO-A", "SECRET-REFRESH-ISO-A", acct_a["id_token"]],
        )
        assert_no_secrets_in_tree(
            acct_a["profile_dir"],
            ["SECRET-ACCESS-ISO-B", "SECRET-REFRESH-ISO-B", acct_b["id_token"]],
        )

    def test_f6_02_forbidden_files_not_copied_and_no_cross_profile_symlinks(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("ForbA", access_token="TOK-FA", seed_profile_token=True)
        acct_b = sb.register_agy_account("ForbB", access_token="TOK-FB", seed_profile_token=True)
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        create_conversation_db(g_a, "cid-forb-1", brain_files={"ok.txt": "safe"})
        seed_forbidden_profile_files(g_a, oauth_secret="TOK-FA", extra_secret="FORB-SECRET-X")

        sb.cli_ok("conversation", "copy", "cid-forb-1", "--from", "ForbA", "--to", "ForbB")
        assert_allowlist_only_copied(g_b, "cid-forb-1", source_secrets=["TOK-FA", "FORB-SECRET-X"])
        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [acct_a["profile_dir"]])

    def test_f6_03_ambient_env_stripped_and_dbus_disabled_on_cross_account_resume(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("EnvA", access_token="TOK-ENVA")
        acct_b = sb.register_agy_account("EnvB", access_token="TOK-ENVB")
        ws = sb.create_workspace("proj-f6-03")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-env-1", workspace_path=ws)

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Env check",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-env-1",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        log = sb.wait_for_agy_logs(1)[0]
        self.assertEqual(log["dbus_session_bus_address"], "disabled:")
        self.assertIsNone(log["gemini_api_key"])
        self.assertIsNone(log["google_api_key"])
        self.assertIsNone(log["google_application_credentials"])
        self.assertIsNone(log["google_genai_use_vertexai"])
        self.assertIsNone(log["google_cloud_access_token"])

    def test_f6_04_daemon_dbs_and_api_responses_never_leak_tokens(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        sec_a = "SUPER-SECRET-TOKEN-AAA"
        sec_b = "SUPER-SECRET-TOKEN-BBB"
        acct_a = sb.register_agy_account("DbLeakA", access_token=sec_a, refresh_token=f"{sec_a}-REF")
        acct_b = sb.register_agy_account("DbLeakB", access_token=sec_b, refresh_token=f"{sec_b}-REF")
        ws = sb.create_workspace("proj-f6-04")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-dbleak", workspace_path=ws)

        copy_resp = sb.ipc_call(
            "conversation.share",
            {"conversation_id": "cid-dbleak", "source_account_id": acct_a["account_id"], "target_account_id": acct_b["account_id"]},
        )
        show_resp = sb.ipc_call("conversation.show", {"conversation_id": "cid-dbleak"})
        sid = sb.cli_ok(
            "session",
            "run",
            "--task",
            "No leak",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-dbleak",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sess_resp = sb.ipc_call("session.get", {"session_id": sid})
        ev_resp = sb.ipc_call("events.query", {"session_id": sid, "limit": 50})
        acct_resp = sb.ipc_call("account.get", {"account_id": acct_a["account_id"]})

        for blob in (copy_resp, show_resp, sess_resp, ev_resp, acct_resp):
            txt = repr(blob)
            self.assertNotIn(sec_a, txt)
            self.assertNotIn(sec_b, txt)

        sb.stop_daemon()
        assert_no_secrets_in_sqlite(sb.db_path, [sec_a, sec_b])
        assert_no_secrets_in_sqlite(sb.accounts_db_path, [sec_a, sec_b])

    def test_f6_05_delete_source_account_after_copy_keeps_target_functional(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("OffboardA", access_token="TOK-OFF-A")
        acct_b = sb.register_agy_account("KeepB", access_token="TOK-KEEP-B")
        ws = sb.create_workspace("proj-f6-05")
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-offboard-1",
            workspace_path=ws,
            turns=[("Before offboard", "Answer preserved")],
            brain_files={"doc.md": "preserved doc"},
        )

        sb.cli_ok("conversation", "copy", "cid-offboard-1", "--from", "OffboardA", "--to", "KeepB")
        sb.run_cli("account", "remove", acct_a["account_id"], "--yes", check=True)

        self.assertFalse(acct_a["profile_dir"].exists())
        self.assertFalse(Path(acct_a["credential_path"]).exists())

        hist_b = sb.cli_ok("conversation", "show", "cid-offboard-1", "--account", acct_b["account_id"])
        self.assertEqual(hist_b["turns"][0]["agent_body"], "Answer preserved")

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Continue after offboard",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-offboard-1",
            "--working-dir",
            str(ws),
        )
        log = sb.wait_for_agy_logs(1)[0]
        self.assertTrue(log["conv_db_valid_sqlite"])
        self.assertIn("TOK-KEEP-B", log["token_text"])


class TestTier1F7SecurityAndProtocol(Tier1Base):
    """F7: Security validation, symlink rejection & WS/IPC auth scoping (5 tests)."""

    def test_f7_01_ws_read_token_allows_list_show_denies_share_and_session(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("WsSecA")
        acct_b = sb.register_agy_account("WsSecB")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-ws-sec")

        with sb.ws_connect(auth_mode="header", token=sb.READ_TOKEN) as ws:
            self.assertTrue(ws.rpc("conversation.list")["ok"])
            self.assertTrue(ws.rpc("conversation.show", {"conversation_id": "cid-ws-sec"})["ok"])

            denied_share = ws.rpc(
                "conversation.share",
                {
                    "conversation_id": "cid-ws-sec",
                    "source_account_id": acct_a["account_id"],
                    "target_account_id": acct_b["account_id"],
                },
            )
            self.assertFalse(denied_share["ok"])
            self.assertEqual(denied_share["error"]["code"], "PermissionDenied")

            denied_run = ws.rpc(
                "session.run",
                {"task_description": "no", "account_id": acct_b["account_id"]},
            )
            self.assertFalse(denied_run["ok"])
            self.assertEqual(denied_run["error"]["code"], "PermissionDenied")

    def test_f7_02_ws_write_token_allows_conversation_share_and_session_run(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("WsWrA", access_token="TOK-WRA")
        acct_b = sb.register_agy_account("WsWrB", access_token="TOK-WRB")
        ws_dir = sb.create_workspace("proj-f7-02")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-ws-wr", workspace_path=ws_dir)

        with sb.ws_connect(auth_mode="none") as ws:
            auth_r = ws.auth(sb.WRITE_TOKEN)
            self.assertTrue(auth_r["ok"])
            self.assertEqual(auth_r["result"]["scope"], "write")

            share_r = ws.rpc(
                "conversation.share",
                {
                    "conversation_id": "cid-ws-wr",
                    "source_account_id": acct_a["account_id"],
                    "target_account_id": acct_b["account_id"],
                },
            )
            self.assertTrue(share_r["ok"], share_r)

            run_r = ws.rpc(
                "session.run",
                {
                    "task_description": "WS write resume",
                    "account_id": acct_b["account_id"],
                    "conversation_id": "cid-ws-wr",
                    "working_dir": str(ws_dir),
                },
            )
            self.assertTrue(run_r["ok"], run_r)
        sb.wait_for_agy_logs(1)

    def test_f7_03_symlink_skipping_in_brain_and_annotations_during_copy(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("SymSrcA")
        acct_b = sb.register_agy_account("SymDstB")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        outside_secret = sb.root / "outside_secret.txt"
        outside_secret.write_text("OUTSIDE-SYMLINK-SECRET", encoding="utf-8")

        create_conversation_db(
            g_a,
            "cid-sym-skip",
            brain_files={"legit.md": "legit content"},
        )
        create_symlink_smuggling_fixture(
            g_a,
            "cid-sym-skip",
            outside_secret,
            symlink_brain=True,
            symlink_annotations=True,
            symlink_db=False,
        )

        res = sb.cli_ok("conversation", "copy", "cid-sym-skip", "--from", "SymSrcA", "--to", "SymDstB")
        self.assertEqual(res["copied_brain_files"], 1)
        self.assertFalse(res["copied_annotations"])
        self.assertTrue((g_b / "brain" / "cid-sym-skip" / "legit.md").is_file())
        self.assertFalse((g_b / "brain" / "cid-sym-skip" / "smuggled_secret.txt").exists())
        self.assertFalse((g_b / "annotations" / "cid-sym-skip.pbtxt").exists())
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["OUTSIDE-SYMLINK-SECRET"])
        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [sb.root])

    def test_f7_04_version_110_and_daemon_status_consistency(self) -> None:
        sb = self._make_sandbox()
        status = sb.cli_ok("status")
        daemon_ver = status["version"]
        self.assertGreaterEqual(_parse_semver(daemon_ver), (1, 1, 0), f"Expected >=1.1.0, got {daemon_ver}")

        ver_proc = sb.run_cli("--version", use_socket_flag=False, check=True)
        cli_ver_text = ver_proc.stdout.strip()
        self.assertIn(daemon_ver, cli_ver_text)

    def test_f7_05_invalid_schema_version_and_unknown_conversation_cmd(self) -> None:
        sb = self._make_sandbox()
        bad_ver = sb.ipc_call("conversation.list", {}, version=2)
        self.assertFalse(bad_ver["ok"])
        self.assertEqual(bad_ver["error"]["code"], "VersionMismatch")

        unknown = sb.ipc_call("conversation.does_not_exist", {})
        self.assertFalse(unknown["ok"])
        self.assertEqual(unknown["error"]["code"], "NotFound")


if __name__ == "__main__":
    unittest.main()
