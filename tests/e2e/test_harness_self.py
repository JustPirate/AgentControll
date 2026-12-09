"""Harness self-tests and baseline v1.0.13 smoke tests."""

from __future__ import annotations

import json
import os
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

_E2E_DIR = Path(__file__).resolve().parent
if str(_E2E_DIR) not in sys.path:
    sys.path.insert(0, str(_E2E_DIR))

from harness import (
    OpenWalWriter,
    Sandbox,
    WsHandshakeError,
    assert_allowlist_only_copied,
    assert_mode,
    assert_no_cross_profile_symlinks,
    assert_no_secrets_in_sqlite,
    assert_no_secrets_in_tree,
    assert_real_host_untouched,
    create_conversation_db,
    seed_forbidden_profile_files,
    snapshot_host_paths,
)


class HarnessSelfAndBaselineTests(unittest.TestCase):
    def _make_sandbox(self, **kwargs: object) -> Sandbox:
        host_snap = snapshot_host_paths()
        sb = Sandbox(**kwargs)  # type: ignore[arg-type]
        self.addCleanup(lambda: assert_real_host_untouched(host_snap))
        self.addCleanup(sb.cleanup)
        return sb

    def test_01_sandbox_isolation_and_daemon_clean_shutdown(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=1.0)
        self.assertLess(len(str(sb.socket_path).encode("utf-8")), 107)
        self.assertTrue(sb.socket_path.exists())
        assert_mode(sb.socket_path, 0o600)

        status_ipc = sb.ipc_call("daemon.status", {})
        self.assertTrue(status_ipc["ok"])
        self.assertEqual(status_ipc["result"]["status"], "running")

        status_cli = sb.cli_ok("status")
        self.assertEqual(status_cli["status"], "running")
        self.assertIn("version", status_cli)

        rc = sb.stop_daemon()
        self.assertEqual(rc, 0)
        self.assertFalse(sb.socket_path.exists())

    def test_02_fake_agy_logging_and_ambient_env_stripping(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=0.2)
        acct = sb.register_agy_account("SelfTest-A", access_token="TOK-SELF-A-123")

        res = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Say hello",
            "--agent-type",
            "agy",
            "--account-id",
            acct["account_id"],
        )
        sid = res["session_id"]

        logs = sb.wait_for_agy_logs(1, timeout=10.0)
        self.assertEqual(len(logs), 1)
        log = logs[0]

        self.assertEqual(Path(log["home"]).resolve(), acct["profile_dir"].resolve())
        self.assertEqual(log["agentcontrol_account_id"], acct["account_id"])
        self.assertEqual(log["antigravity_account_id"], acct["account_id"])
        self.assertEqual(log["dbus_session_bus_address"], "disabled:")
        self.assertIsNone(log["gemini_api_key"])
        self.assertIsNone(log["google_api_key"])
        self.assertIsNone(log["google_application_credentials"])
        self.assertIsNone(log["google_genai_use_vertexai"])
        self.assertIsNone(log["google_cloud_access_token"])
        self.assertTrue(log["token_path_exists"])
        self.assertIn("TOK-SELF-A-123", log["token_text"])

        sb.wait_for_session_state(sid, ["stopped", "working"], timeout=5.0)

    def test_03_sqlite_wal_fixture_and_open_wal_writer(self) -> None:
        sb = self._make_sandbox(auto_start=False)
        gdir = sb.host_gemini_dir()
        cid = "conv-wal-self-1"
        cdb = create_conversation_db(
            gdir,
            cid,
            title="WAL Self Test",
            turns=[("Prompt 1", "Reply 1")],
            brain_files={"plan.md": "# Plan\n"},
            annotation_text="label: test\n",
            wal_mode=True,
        )
        self.assertGreaterEqual(cdb.stat().st_size, 100)
        self.assertTrue(cdb.read_bytes().startswith(b"SQLite format 3\x00"))
        assert_mode(gdir / "annotations" / f"{cid}.pbtxt", 0o600)

        sum_db = gdir / "conversation_summaries.db"
        with OpenWalWriter(sum_db) as wal:
            wal.execute_and_commit_to_wal(
                "UPDATE conversation_summaries SET title = ? WHERE conversation_id = ?",
                ("Updated In WAL", cid),
            )
            self.assertGreater(wal.wal_size(), 0)
            ro = sqlite3.connect(f"file:{sum_db}?mode=ro", uri=True)
            try:
                row = ro.execute(
                    "SELECT title FROM conversation_summaries WHERE conversation_id = ?",
                    (cid,),
                ).fetchone()
                self.assertEqual(row[0], "Updated In WAL")
            finally:
                ro.close()

    def test_04_ws_client_auth_modes_and_scope_enforcement(self) -> None:
        sb = self._make_sandbox()

        # 1. Header Bearer auth (Admin)
        with sb.ws_connect(auth_mode="header", token=sb.ADMIN_TOKEN) as ws:
            resp = ws.rpc("daemon.status")
            self.assertTrue(resp["ok"])
            self.assertEqual(resp["result"]["status"], "running")

        # 2. Query ?token= auth (Write)
        with sb.ws_connect(auth_mode="query", token=sb.WRITE_TOKEN) as ws:
            resp = ws.rpc("conversation.list")
            self.assertTrue(resp["ok"])

        # 3. Invalid header / query rejected with HTTP 401
        with self.assertRaises(WsHandshakeError) as ctx1:
            sb.ws_connect(auth_mode="header", token="wrong-token")
        self.assertEqual(ctx1.exception.status_code, 401)

        with self.assertRaises(WsHandshakeError) as ctx2:
            sb.ws_connect(auth_mode="query", token="wrong-token")
        self.assertEqual(ctx2.exception.status_code, 401)

        # 4. In-band auth + Read token scope enforcement
        with sb.ws_connect(auth_mode="none") as ws:
            unauth = ws.rpc("daemon.status")
            self.assertFalse(unauth["ok"])
            self.assertEqual(unauth["error"]["code"], "Unauthorized")

            bad_auth = ws.auth("invalid-tok")
            self.assertFalse(bad_auth["ok"])
            self.assertEqual(bad_auth["error"]["code"], "Unauthorized")

            good_auth = ws.auth(sb.READ_TOKEN)
            self.assertTrue(good_auth["ok"])
            self.assertEqual(good_auth["result"]["scope"], "read")

            allowed = ws.rpc("conversation.list")
            self.assertTrue(allowed["ok"])

            denied = ws.rpc(
                "session.create",
                {"task_description": "x", "agent_type": "agy"},
            )
            self.assertFalse(denied["ok"])
            self.assertEqual(denied["error"]["code"], "PermissionDenied")

    def test_05_credential_leakage_and_symlink_detectors(self) -> None:
        sb = self._make_sandbox(auto_start=False)
        acct_a = sb.profile_dir("acctA")
        acct_b = sb.profile_dir("acctB")
        g_a = acct_a / ".gemini" / "antigravity-cli"
        g_b = acct_b / ".gemini" / "antigravity-cli"
        g_a.mkdir(parents=True, exist_ok=True)
        g_b.mkdir(parents=True, exist_ok=True)

        seed_forbidden_profile_files(g_a, oauth_secret="SECRET-AAA")
        assert_no_secrets_in_tree(acct_b, ["SECRET-AAA"])

        # Positive detection when secret is leaked into profile B
        leaked_file = g_b / "leaked.txt"
        leaked_file.write_text("oops SECRET-AAA", encoding="utf-8")
        with self.assertRaises(AssertionError):
            assert_no_secrets_in_tree(acct_b, ["SECRET-AAA"])
        leaked_file.unlink()

        # Positive detection when secret is leaked into SQLite
        db_b = g_b / "test.db"
        conn = sqlite3.connect(str(db_b))
        conn.execute("CREATE TABLE t (v TEXT)")
        conn.execute("INSERT INTO t VALUES ('SECRET-AAA')")
        conn.commit()
        conn.close()
        with self.assertRaises(AssertionError):
            assert_no_secrets_in_sqlite(db_b, ["SECRET-AAA"])

        # Positive detection on cross-profile symlink
        bad_link_dir = g_b / "brain" / "c1"
        bad_link_dir.mkdir(parents=True, exist_ok=True)
        os.symlink(g_a / "antigravity-oauth-token", bad_link_dir / "link.txt")
        with self.assertRaises(AssertionError):
            assert_no_cross_profile_symlinks(acct_b, [acct_a])

        # Positive detection when antigravity-oauth-token itself is a symlink
        create_conversation_db(g_b, "c-tok-sym")
        tok_link = g_b / "antigravity-oauth-token"
        os.symlink(g_a / "antigravity-oauth-token", tok_link)
        with self.assertRaises(AssertionError):
            assert_allowlist_only_copied(g_b, "c-tok-sym")
        tok_link.unlink()

    def test_06_baseline_account_register_list_disable_enable(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("Baseline-Acct", concurrency_cap=3, tags=["smoke", "agy"])

        listed = sb.cli_ok("account", "list")
        accounts = listed["accounts"]
        self.assertEqual(len(accounts), 1)
        self.assertEqual(accounts[0]["id"], acct["account_id"])
        self.assertEqual(accounts[0]["label"], "Baseline-Acct")
        self.assertEqual(accounts[0]["state"], "active")

        got = sb.cli_ok("account", "get", acct["account_id"])
        self.assertEqual(got["concurrency_cap"], 3)

        sb.cli_ok("account", "disable", acct["account_id"])
        got2 = sb.cli_ok("account", "get", acct["account_id"])
        self.assertEqual(got2["state"], "disabled")

        sb.cli_ok("account", "enable", acct["account_id"])
        got3 = sb.cli_ok("account", "get", acct["account_id"])
        self.assertEqual(got3["state"], "active")

    def test_07_baseline_conversation_list_discovers_host_and_profile(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("Profile-Acct")

        create_conversation_db(
            sb.host_gemini_dir(),
            "host-cid-001",
            title="Host Conversation",
            workspace_path=sb.default_ws,
        )
        create_conversation_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "prof-cid-001",
            title="Profile Conversation",
            workspace_path=sb.default_ws,
        )

        res = sb.cli_ok("conversation", "list")
        convs = {c["conversation_id"]: c for c in res["conversations"]}
        self.assertIn("host-cid-001", convs)
        self.assertIn("prof-cid-001", convs)
        self.assertTrue(convs["host-cid-001"]["is_external"])
        self.assertIsNone(convs["host-cid-001"].get("account_id"))
        self.assertFalse(convs["prof-cid-001"]["is_external"])
        self.assertEqual(convs["prof-cid-001"]["account_id"], acct["account_id"])

    def test_08_baseline_session_lifecycle_and_event_store_verify(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct = sb.register_agy_account("Lifecycle-Acct", access_token="TOK-LIFE-999")

        created = sb.cli_ok(
            "session",
            "create",
            "--task",
            "Lifecycle baseline",
            "--agent-type",
            "agy",
            "--account-id",
            acct["account_id"],
        )
        sid = created["session_id"]
        sb.cli_ok("session", "start", sid)
        sb.wait_for_agy_logs(1, timeout=10.0)
        sb.wait_for_session_state(sid, ["working"], timeout=5.0)

        sb.cli_ok("session", "stop", sid, "--reason", "done")
        sb.wait_for_session_state(sid, ["stopped"], timeout=5.0)
        sb.cli_ok("session", "remove", sid)

        sb.stop_daemon()
        proc = sb.run_cli("events", "verify", "--db", str(sb.db_path), json_mode=True, check=True)
        report = json.loads(proc.stdout.strip())
        self.assertTrue(report["is_valid"])
        self.assertEqual(report["gap_count"], 0)
        assert_no_secrets_in_sqlite(sb.db_path, ["TOK-LIFE-999"])

    def test_09_sandbox_cleans_up_on_daemon_startup_failure(self) -> None:
        holder = self._make_sandbox(auto_start=False)
        failing_daemon = holder.bin_dir / "failing-agentcontrold"
        failing_daemon.write_text("#!/bin/sh\necho 'boom' >&2\nexit 42\n", encoding="utf-8")
        os.chmod(failing_daemon, 0o755)

        tmp_root = Path(tempfile.gettempdir())
        before_roots = {p.name for p in tmp_root.glob("ac-e2e-*")}

        prev_daemon_bin = os.environ.get("AGENTCONTROLD_BIN")
        os.environ["AGENTCONTROLD_BIN"] = str(failing_daemon)
        try:
            with self.assertRaises(RuntimeError) as ctx:
                Sandbox(auto_start=True)
            self.assertIn("rc=42", str(ctx.exception))
        finally:
            if prev_daemon_bin is None:
                os.environ.pop("AGENTCONTROLD_BIN", None)
            else:
                os.environ["AGENTCONTROLD_BIN"] = prev_daemon_bin

        after_roots = {p.name for p in tmp_root.glob("ac-e2e-*")}
        self.assertEqual(after_roots, before_roots)


if __name__ == "__main__":
    unittest.main()
