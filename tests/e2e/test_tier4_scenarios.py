"""Tier 4 E2E Tests: 6 Real-World Multi-Account Application Scenarios."""

from __future__ import annotations

import json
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
    seed_forbidden_profile_files,
    snapshot_host_paths,
)


def _parse_semver(ver: str) -> tuple[int, int, int]:
    core = ver.strip().lstrip("v").split("-", 1)[0].split("+", 1)[0]
    parts = core.split(".")
    return (int(parts[0]), int(parts[1]), int(parts[2]))


class Tier4ScenarioTests(unittest.TestCase):
    def _make_sandbox(self, **kwargs: object) -> Sandbox:
        snap = snapshot_host_paths()
        sb = Sandbox(**kwargs)  # type: ignore[arg-type]
        self.addCleanup(lambda: assert_real_host_untouched(snap))
        self.addCleanup(sb.cleanup)
        return sb

    def test_scenario_1_quota_exhaustion_handoff(self) -> None:
        """Scenario 1: Account A hits quota mid-conversation; inspect, copy/resume under B, continue cleanly."""
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account(
            "QuotaA",
            access_token="QUOTA-SECRET-A",
            refresh_token="QUOTA-REFRESH-A",
            seed_profile_token=True,
        )
        acct_b = sb.register_agy_account(
            "QuotaB",
            access_token="QUOTA-SECRET-B",
            refresh_token="QUOTA-REFRESH-B",
            seed_profile_token=True,
        )
        ws = sb.create_workspace("quota-repo")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        cid = "cid-quota-handoff-01"
        create_conversation_db(
            g_a,
            cid,
            title="Fix Payment Retry Bug",
            preview="Identified exponential backoff bug",
            workspace_path=ws,
            turns=[
                ("Investigate retry bug in checkout.rs", "Found missing jitter in retry loop."),
                ("Write the fix and run tests", "Quota exceeded while running cargo test."),
            ],
            brain_files={"task.md": "- [x] Locate bug\n- [ ] Apply patch\n"},
            annotation_text='quota_hit: true\n',
        )
        seed_forbidden_profile_files(g_a, oauth_secret="QUOTA-SECRET-A", extra_secret="QUOTA-PRIVATE-A")

        # Step 1: User inspects history before resuming on Account B
        hist = sb.cli_ok("conversation", "show", cid, "--account", "QuotaA")
        self.assertEqual(len(hist["turns"]), 2)
        self.assertIn("Quota exceeded", hist["turns"][1]["agent_body"])

        # Step 2: Disable exhausted Account A, resume conversation under Account B
        sb.cli_ok("account", "disable", acct_a["account_id"])
        sid_b = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Finish retry fix",
            "--account-id",
            acct_b["account_id"],
            "-c",
            cid,
            "--from-account",
            "QuotaA",
            "--working-dir",
            str(ws),
        )["session_id"]

        log_b = sb.wait_for_agy_logs(1)[0]
        self.assertEqual(log_b["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(log_b["conversation_id"], cid)
        self.assertEqual(Path(log_b["pwd"]).resolve(), ws.resolve())
        self.assertIn("QUOTA-SECRET-B", log_b["token_text"])
        self.assertTrue(log_b["conv_db_valid_sqlite"])

        # Step 3: Steer live session on B and verify clean isolation
        sb.cli_ok("session", "steer", sid_b, "--message", "Run cargo test now")
        sb.cli_ok("session", "stop", sid_b)
        sb.wait_for_session_state(sid_b, ["stopped"])

        assert_allowlist_only_copied(g_b, cid, source_secrets=["QUOTA-SECRET-A", "QUOTA-PRIVATE-A"])
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["QUOTA-SECRET-A", "QUOTA-REFRESH-A", "QUOTA-PRIVATE-A"])
        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [acct_a["profile_dir"]])

    def test_scenario_2_live_session_account_switch_with_active_cid(self) -> None:
        """Scenario 2: Active session on A switches to B; preflight imports history, stops A, starts B."""
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("SwitchLiveA", access_token="LIVE-SW-TOK-A")
        acct_b = sb.register_agy_account("SwitchLiveB", access_token="LIVE-SW-TOK-B")
        ws = sb.create_workspace("live-switch-repo")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        cid = "cid-live-switch-02"
        create_conversation_db(
            g_a,
            cid,
            title="Live Switch Session",
            workspace_path=ws,
            turns=[("Start refactor", "Refactored module 1")],
            brain_files={"implementation_plan.md": "# Plan\nPhase 2 next\n"},
            annotation_text='phase: 2\n',
        )

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Active refactor",
            "--account-id",
            acct_a["account_id"],
            "-c",
            cid,
            "--working-dir",
            str(ws),
        )["session_id"]
        log_a = sb.wait_for_agy_logs(1)[0]
        self.assertIn("LIVE-SW-TOK-A", log_a["token_text"])
        sb.wait_for_session_state(sid_a, ["working"])

        sw = sb.cli_ok("session", "switch-account", sid_a, acct_b["account_id"])
        sid_b = sw["active_session_id"]
        self.assertNotEqual(sid_a, sid_b)

        logs = sb.wait_for_agy_logs(2)
        log_b = logs[1]
        self.assertEqual(log_b["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(log_b["conversation_id"], cid)
        self.assertEqual(Path(log_b["pwd"]).resolve(), ws.resolve())
        self.assertIn("LIVE-SW-TOK-B", log_b["token_text"])
        self.assertTrue(log_b["conv_db_valid_sqlite"])
        self.assertTrue(log_b["annotations_exists"])

        sb.wait_for_session_state(sid_a, ["handed_off"])
        sb.wait_for_session_state(sid_b, ["working"])
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["LIVE-SW-TOK-A"])
        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [acct_a["profile_dir"]])
        self.assertTrue((g_b / "brain" / cid / "implementation_plan.md").is_file())

    def test_scenario_3_host_to_profile_migration_and_offboarding(self) -> None:
        """Scenario 3: Host ~/.gemini chat -> copy to A -> copy to B -> delete A -> B retains & resumes."""
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("MigA", access_token="MIG-TOK-A")
        acct_b = sb.register_agy_account("MigB", access_token="MIG-TOK-B")
        ws = sb.create_workspace("host-migration-repo")

        cid = "cid-host-mig-03"
        create_conversation_db(
            sb.host_gemini_dir(),
            cid,
            title="Legacy Host Thread",
            workspace_path=ws,
            turns=[("Host question", "Host answer"), ("Follow-up", "Detailed migration plan")],
            brain_files={"notes.md": "migrated from host", "sub/spec.txt": "spec v1"},
            annotation_text='origin: "host"\n',
        )

        # Inspect host chat
        host_list = sb.cli_ok("conversation", "list")
        self.assertEqual([c["conversation_id"] for c in host_list["conversations"]], [cid])

        # Copy Host -> A, then A -> B
        r_a = sb.cli_ok("conversation", "copy", cid, "--to", "MigA")
        self.assertTrue(r_a["source_is_external"])
        r_b = sb.cli_ok("conversation", "copy", cid, "--from", "MigA", "--to", "MigB")
        self.assertFalse(r_b["source_is_external"])

        # Offboard Account A completely
        sb.run_cli("account", "remove", "MigA", "--yes", check=True)
        self.assertFalse(acct_a["profile_dir"].exists())
        self.assertFalse(Path(acct_a["credential_path"]).exists())

        # Account B still owns independent full history + brain + annotations and launches cleanly
        hist_b = sb.cli_ok("conversation", "show", cid, "--account", "MigB")
        self.assertEqual(len(hist_b["turns"]), 2)
        self.assertEqual(hist_b["turns"][1]["agent_body"], "Detailed migration plan")

        g_b = sb.profile_gemini_dir(acct_b["account_id"])
        self.assertEqual((g_b / "brain" / cid / "sub" / "spec.txt").read_text(), "spec v1")
        assert_mode(g_b / "annotations" / f"{cid}.pbtxt", 0o600)

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Continue after offboard",
            "--account-id",
            acct_b["account_id"],
            "-c",
            cid,
            "--working-dir",
            str(ws),
        )
        log_b = sb.wait_for_agy_logs(1)[0]
        self.assertIn("MIG-TOK-B", log_b["token_text"])
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["MIG-TOK-A"])

    def test_scenario_4_multi_account_ws_collaborative_debugging(self) -> None:
        """Scenario 4: Read WS client views A's chat & is denied share; Write WS client copies & resumes on B."""
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("CollabA", access_token="COLLAB-TOK-A")
        acct_b = sb.register_agy_account("CollabB", access_token="COLLAB-TOK-B")
        ws_dir = sb.create_workspace("collab-ws")

        cid = "cid-collab-ws-04"
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            cid,
            title="Flaky Test Investigation",
            workspace_path=ws_dir,
            turns=[("Why did test_timeout flake?", "Race in socket polling.")],
        )

        with sb.ws_connect(auth_mode="header", token=sb.READ_TOKEN) as ws_ro:
            listed = ws_ro.rpc("conversation.list", {"account_id": acct_a["account_id"]})
            self.assertTrue(listed["ok"])
            self.assertEqual(listed["result"]["conversations"][0]["conversation_id"], cid)

            shown = ws_ro.rpc("conversation.show", {"conversation_id": cid, "account_id": acct_a["account_id"]})
            self.assertTrue(shown["ok"])
            self.assertIn("Race in socket polling.", shown["result"]["turns"][0]["agent_body"])

            denied = ws_ro.rpc(
                "conversation.share",
                {
                    "conversation_id": cid,
                    "source_account_id": acct_a["account_id"],
                    "target_account_id": acct_b["account_id"],
                },
            )
            self.assertFalse(denied["ok"])
            self.assertEqual(denied["error"]["code"], "PermissionDenied")

        with sb.ws_connect(auth_mode="query", token=sb.WRITE_TOKEN) as ws_rw:
            shared = ws_rw.rpc(
                "conversation.share",
                {
                    "conversation_id": cid,
                    "source_account_id": acct_a["account_id"],
                    "target_account_id": acct_b["account_id"],
                },
            )
            self.assertTrue(shared["ok"], shared)

            started = ws_rw.rpc(
                "session.run",
                {
                    "task_description": "Fix flaky poll",
                    "account_id": acct_b["account_id"],
                    "conversation_id": cid,
                    "working_dir": str(ws_dir),
                },
            )
            self.assertTrue(started["ok"], started)
            sid_b = started["result"]["session_id"]

        log_b = sb.wait_for_agy_logs(1)[0]
        self.assertEqual(log_b["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(log_b["conversation_id"], cid)
        self.assertIn("COLLAB-TOK-B", log_b["token_text"])

        events = sb.ipc_call("events.query", {"session_id": sid_b, "limit": 50})
        self.assertTrue(events["ok"])
        self.assertGreater(len(events["result"]["events"]), 0)
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["COLLAB-TOK-A"])
        sb.stop_daemon()
        assert_no_secrets_in_sqlite(sb.db_path, ["COLLAB-TOK-A", "COLLAB-TOK-B"])

    def test_scenario_5_live_wal_concurrent_copy_and_divergence(self) -> None:
        """Scenario 5: A holds uncheckpointed WAL frames; B copies; A & B diverge independently."""
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("DivA", access_token="DIV-TOK-A")
        acct_b = sb.register_agy_account("DivB", access_token="DIV-TOK-B")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        cid = "cid-wal-diverge-05"
        cdb_a = create_conversation_db(
            g_a,
            cid,
            title="Shared Origin",
            turns=[("Base Q", "Base A")],
            wal_mode=True,
        )
        sum_a = g_a / "conversation_summaries.db"

        with OpenWalWriter(cdb_a) as c_wal, OpenWalWriter(sum_a) as s_wal:
            c_wal.execute_and_commit_to_wal(
                "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (50, 1, 1, ?)",
                (b"LIVE-WAL-FRAME-50",),
            )
            s_wal.execute_and_commit_to_wal(
                "UPDATE conversation_summaries SET title = 'Live WAL Branch Point' WHERE conversation_id = ?",
                (cid,),
            )
            sb.cli_ok("conversation", "copy", cid, "--from", "DivA", "--to", "DivB")

        # Diverge both profiles with distinct post-copy edits
        conn_a = sqlite3.connect(str(cdb_a))
        conn_a.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (60, 2, 1, ?)",
            (b"ONLY-IN-A-60",),
        )
        conn_a.commit()
        conn_a.close()

        cdb_b = g_b / "conversations" / f"{cid}.db"
        conn_b = sqlite3.connect(str(cdb_b))
        conn_b.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (60, 2, 1, ?)",
            (b"ONLY-IN-B-60",),
        )
        conn_b.commit()
        conn_b.close()

        # Verify both captured frame 50 and diverged cleanly on frame 60
        ra = sqlite3.connect(f"file:{cdb_a}?mode=ro", uri=True)
        rb = sqlite3.connect(f"file:{cdb_b}?mode=ro", uri=True)
        try:
            self.assertEqual(ra.execute("SELECT step_payload FROM steps WHERE idx = 50").fetchone()[0], b"LIVE-WAL-FRAME-50")
            self.assertEqual(rb.execute("SELECT step_payload FROM steps WHERE idx = 50").fetchone()[0], b"LIVE-WAL-FRAME-50")
            self.assertEqual(ra.execute("SELECT step_payload FROM steps WHERE idx = 60").fetchone()[0], b"ONLY-IN-A-60")
            self.assertEqual(rb.execute("SELECT step_payload FROM steps WHERE idx = 60").fetchone()[0], b"ONLY-IN-B-60")
        finally:
            ra.close()
            rb.close()

        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [acct_a["profile_dir"]])
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["DIV-TOK-A"])

    def test_scenario_6_multi_workspace_and_v110_release_hygiene(self) -> None:
        """Scenario 6: 3 accounts (Work, Personal, Staging) across 2 workspaces + v1.1.0 release hygiene."""
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        work_a = sb.register_agy_account("Work", access_token="HYG-WORK")
        personal_b = sb.register_agy_account("Personal", access_token="HYG-PERSONAL")
        staging_c = sb.register_agy_account("Staging", access_token="HYG-STAGING")

        ws1 = sb.create_workspace("repo-frontend")
        ws2 = sb.create_workspace("repo-backend")

        create_conversation_db(sb.profile_gemini_dir(work_a["account_id"]), "cid-fe-1", title="Frontend Fix", workspace_path=ws1)
        create_conversation_db(sb.profile_gemini_dir(personal_b["account_id"]), "cid-be-1", title="Backend Fix", workspace_path=ws2)

        # CLI --version and daemon.status >= 1.1.0
        status = sb.cli_ok("status")
        self.assertGreaterEqual(_parse_semver(status["version"]), (1, 1, 0))
        ver_proc = sb.run_cli("--version", use_socket_flag=False, check=True)
        self.assertIn(status["version"], ver_proc.stdout)

        # Plain CLI pipeline filtering + copy + cross-workspace launch
        plain_work = sb.run_cli("conversation", "list", "--account", "Work", "--plain", check=True)
        self.assertIn("cid-fe-1", plain_work.stdout)
        self.assertNotIn("cid-be-1", plain_work.stdout)

        sb.cli_ok("conversation", "copy", "cid-fe-1", "--from", "Work", "--to", "Staging")
        sb.cli_ok("conversation", "copy", "cid-be-1", "--from", "Personal", "--to", "Staging")

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Staging FE",
            "--account-id",
            staging_c["account_id"],
            "-c",
            "cid-fe-1",
            "--working-dir",
            str(ws1),
        )
        sb.wait_for_agy_logs(1)
        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Staging BE",
            "--account-id",
            staging_c["account_id"],
            "-c",
            "cid-be-1",
            "--working-dir",
            str(ws2),
        )

        logs = sb.wait_for_agy_logs(2)
        by_cid = {r["conversation_id"]: r for r in logs}
        self.assertEqual(set(by_cid.keys()), {"cid-fe-1", "cid-be-1"})
        self.assertEqual(Path(by_cid["cid-fe-1"]["pwd"]).resolve(), ws1.resolve())
        self.assertEqual(Path(by_cid["cid-be-1"]["pwd"]).resolve(), ws2.resolve())

        # Doctor JSON sanity in sandbox
        doc_proc = sb.run_cli("doctor", "--json", use_socket_flag=False, check=False)
        doc_data = json.loads(doc_proc.stdout.strip())
        self.assertIsInstance(doc_data, dict)

        assert_no_secrets_in_tree(staging_c["profile_dir"], ["HYG-WORK", "HYG-PERSONAL"])


if __name__ == "__main__":
    unittest.main()
