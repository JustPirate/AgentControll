"""Tier 3 E2E Tests: Pairwise cross-feature combination tests (10 tests)."""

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


class Tier3PairwiseTests(unittest.TestCase):
    def _make_sandbox(self, **kwargs: object) -> Sandbox:
        snap = snapshot_host_paths()
        sb = Sandbox(**kwargs)  # type: ignore[arg-type]
        self.addCleanup(lambda: assert_real_host_untouched(snap))
        self.addCleanup(sb.cleanup)
        return sb

    def test_01_f1_f2_f3_f4_discover_show_copy_resume_pipeline(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("PipeA", access_token="TOK-PIPE-A")
        acct_b = sb.register_agy_account("PipeB", access_token="TOK-PIPE-B")
        ws = sb.create_workspace("ws-t3-01")

        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-pipe-01",
            title="Pipeline Chat",
            workspace_path=ws,
            turns=[("Step 1 user", "Step 1 agent"), ("Step 2 user", "Step 2 agent")],
            brain_files={"design.md": "# Design\n"},
        )

        listed = sb.cli_ok("conversation", "list", "--account", "PipeA")
        self.assertEqual([c["conversation_id"] for c in listed["conversations"]], ["cid-pipe-01"])

        shown = sb.cli_ok("conversation", "show", "cid-pipe-01", "--account", "PipeA")
        self.assertEqual(len(shown["turns"]), 2)

        copied = sb.cli_ok("conversation", "copy", "cid-pipe-01", "--from", "PipeA", "--to", "PipeB")
        self.assertFalse(copied["already_present"])

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Resume pipeline",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-pipe-01",
            "--working-dir",
            str(ws),
        )
        log = sb.wait_for_agy_logs(1)[0]
        self.assertEqual(log["agentcontrol_account_id"], acct_b["account_id"])
        self.assertEqual(log["conversation_id"], "cid-pipe-01")
        self.assertIn("TOK-PIPE-B", log["token_text"])
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["TOK-PIPE-A"])

    def test_02_f3_f4_f5_f6_copy_delete_source_resume_then_handoff_to_third(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("ChainA", access_token="TOK-CH-A")
        acct_b = sb.register_agy_account("ChainB", access_token="TOK-CH-B")
        acct_c = sb.register_agy_account("ChainC", access_token="TOK-CH-C")
        ws = sb.create_workspace("ws-t3-02")

        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-chain-3",
            workspace_path=ws,
            brain_files={"summary.md": "chain context"},
        )

        sb.cli_ok("conversation", "copy", "cid-chain-3", "--from", "ChainA", "--to", "ChainB")
        sb.run_cli("account", "remove", acct_a["account_id"], "--yes", check=True)

        sid_b = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Run on B",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-chain-3",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)

        ho = sb.cli_ok("session", "handoff", sid_b, "--account-id", acct_c["account_id"])
        sid_c = ho["successor_session_id"]
        logs = sb.wait_for_agy_logs(2)
        self.assertEqual(logs[1]["agentcontrol_account_id"], acct_c["account_id"])
        self.assertEqual(logs[1]["conversation_id"], "cid-chain-3")
        self.assertIn("TOK-CH-C", logs[1]["token_text"])
        sb.wait_for_session_state(sid_c, ["working"])

        assert_no_secrets_in_tree(acct_c["profile_dir"], ["TOK-CH-A", "TOK-CH-B"])
        assert_no_cross_profile_symlinks(
            acct_c["profile_dir"], [acct_a["profile_dir"], acct_b["profile_dir"]]
        )

    def test_03_f1_f3_f4_host_to_a_then_a_to_b_preserves_parent_lineage(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("LinA", access_token="TOK-LINA")
        acct_b = sb.register_agy_account("LinB", access_token="TOK-LINB")
        ws = sb.create_workspace("ws-t3-03")

        create_conversation_db(
            sb.host_gemini_dir(),
            "cid-lineage-1",
            title="Host Root",
            parent_id="cid-ancestor-0",
            workspace_path=ws,
        )

        sb.cli_ok("conversation", "copy", "cid-lineage-1", "--to", "LinA")
        sb.cli_ok("conversation", "copy", "cid-lineage-1", "--from", "LinA", "--to", "LinB")

        # Verify parent_id preserved in target B's conversation_summaries.db
        sum_b = sb.profile_gemini_dir(acct_b["account_id"]) / "conversation_summaries.db"
        conn = sqlite3.connect(f"file:{sum_b}?mode=ro", uri=True)
        try:
            parent_row = conn.execute(
                "SELECT parent_id FROM conversation_parents WHERE conversation_id = 'cid-lineage-1'"
            ).fetchone()
            self.assertIsNotNone(parent_row)
            self.assertEqual(parent_row[0], "cid-ancestor-0")
        finally:
            conn.close()

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Run lineage B",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-lineage-1",
            "--working-dir",
            str(ws),
        )
        log = sb.wait_for_agy_logs(1)[0]
        self.assertEqual(log["conversation_id"], "cid-lineage-1")
        self.assertIn("TOK-LINB", log["token_text"])

    def test_04_f2_f3_f7_ws_read_show_ws_write_copy_cli_resume(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        acct_a = sb.register_agy_account("WsMixA", access_token="TOK-WMA")
        acct_b = sb.register_agy_account("WsMixB", access_token="TOK-WMB")
        ws_dir = sb.create_workspace("ws-t3-04")
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-wsmix",
            workspace_path=ws_dir,
            turns=[("WS Q", "WS A")],
        )

        with sb.ws_connect(auth_mode="header", token=sb.READ_TOKEN) as ws_read:
            show_r = ws_read.rpc("conversation.show", {"conversation_id": "cid-wsmix"})
            self.assertTrue(show_r["ok"])
            self.assertEqual(show_r["result"]["turns"][0]["user_body"], "WS Q")

        with sb.ws_connect(auth_mode="query", token=sb.WRITE_TOKEN) as ws_write:
            share_r = ws_write.rpc(
                "conversation.share",
                {
                    "conversation_id": "cid-wsmix",
                    "source_account_id": acct_a["account_id"],
                    "target_account_id": acct_b["account_id"],
                },
            )
            self.assertTrue(share_r["ok"], share_r)

        sb.cli_ok(
            "session",
            "run",
            "--task",
            "CLI after WS",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-wsmix",
            "--working-dir",
            str(ws_dir),
        )
        log = sb.wait_for_agy_logs(1)[0]
        self.assertIn("TOK-WMB", log["token_text"])
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["TOK-WMA"])

    def test_05_f1_f2_f6_cli_plain_and_json_pipelines_agree(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("PipeFmtA", access_token="TOK-PF-A")
        acct_b = sb.register_agy_account("PipeFmtB", access_token="TOK-PF-B")
        create_conversation_db(
            sb.profile_gemini_dir(acct_a["account_id"]),
            "cid-fmt-1",
            title="Formatting Consistency",
            turns=[("Prompt One", "Reply One"), ("Prompt Two", "Reply Two")],
        )

        json_list = sb.cli_ok("conversation", "list", "--account", "PipeFmtA")
        plain_list = sb.run_cli("conversation", "list", "--account", "PipeFmtA", "--plain", check=True)
        self.assertEqual(len(json_list["conversations"]), 1)
        self.assertEqual(json_list["conversations"][0].get("account_label"), "PipeFmtA")
        self.assertEqual(json_list["conversations"][0].get("account_id"), acct_a["account_id"])
        self.assertIn("cid-fmt-1", plain_list.stdout)
        self.assertIn("Formatting Consistency", plain_list.stdout)
        self.assertTrue(
            "PipeFmtA" in plain_list.stdout or acct_a["account_id"] in plain_list.stdout,
            f"Expected account label or ID in plain list output: {plain_list.stdout!r}",
        )

        json_show = sb.cli_ok(
            "conversation", "show", "cid-fmt-1", "--account", "PipeFmtA", "--limit", "1"
        )
        self.assertEqual(len(json_show["turns"]), 1)
        self.assertEqual(json_show["turns"][0]["user_body"], "Prompt Two")
        self.assertEqual(json_show["turns"][0]["agent_body"], "Reply Two")

        plain_show = sb.run_cli(
            "conversation", "show", "cid-fmt-1", "--account", "PipeFmtA", "--limit", "1", "--plain", check=True
        )
        self.assertIn("Prompt Two", plain_show.stdout)
        self.assertNotIn("Prompt One", plain_show.stdout)

        plain_copy = sb.run_cli(
            "conversation", "copy", "cid-fmt-1", "--from", "PipeFmtA", "--to", "PipeFmtB", "--plain", check=True
        )
        self.assertIn("cid-fmt-1", plain_copy.stdout)
        self.assertNotIn("TOK-PF-A", plain_copy.stdout)
        self.assertNotIn("TOK-PF-B", plain_copy.stdout)

    def test_06_f3_f5_f6_live_handoff_imports_allowlist_strips_env_skips_forbidden(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("HoAllowA", access_token="TOK-HOA", seed_profile_token=True)
        acct_b = sb.register_agy_account("HoAllowB", access_token="TOK-HOB", seed_profile_token=True)
        ws = sb.create_workspace("ws-t3-06")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        create_conversation_db(
            g_a,
            "cid-ho-allow",
            workspace_path=ws,
            brain_files={"report.md": "handoff brain"},
            annotation_text='handoff: "yes"\n',
        )
        seed_forbidden_profile_files(g_a, oauth_secret="TOK-HOA", extra_secret="FORBIDDEN-HO-SECRET")

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Live handoff allowlist",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-ho-allow",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)

        sb.cli_ok("session", "handoff", sid_a, "--account-id", acct_b["account_id"])
        log_b = sb.wait_for_agy_logs(2)[1]
        self.assertEqual(log_b["dbus_session_bus_address"], "disabled:")
        self.assertIsNone(log_b["gemini_api_key"])
        self.assertTrue(log_b["annotations_exists"])
        assert_allowlist_only_copied(g_b, "cid-ho-allow", source_secrets=["TOK-HOA", "FORBIDDEN-HO-SECRET"])

    def test_07_f2_f3_f7_non_fts_wal_copy_filters_symlinks_then_show(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("NonFtsWalA")
        acct_b = sb.register_agy_account("NonFtsWalB")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        secret_file = sb.root / "host_secret_t3.txt"
        secret_file.write_text("SECRET-SMUGGLED-T3", encoding="utf-8")

        cdb = create_minimal_non_fts_summary_db(
            g_a,
            "cid-nofts-wal-sym",
            title="Initial Non-FTS",
            brain_files={"safe.md": "safe content"},
        )
        create_symlink_smuggling_fixture(
            g_a,
            "cid-nofts-wal-sym",
            secret_file,
            symlink_brain=True,
            symlink_annotations=True,
            symlink_db=False,
        )

        with OpenWalWriter(g_a / "conversation_summaries.db") as wal:
            wal.execute_and_commit_to_wal(
                "UPDATE conversation_summaries SET title = 'WAL Updated Non-FTS' WHERE conversation_id = 'cid-nofts-wal-sym'"
            )
            res = sb.cli_ok(
                "conversation", "copy", "cid-nofts-wal-sym", "--from", "NonFtsWalA", "--to", "NonFtsWalB"
            )
            self.assertEqual(res["copied_brain_files"], 1)
            self.assertFalse(res["copied_annotations"])

        hist = sb.cli_ok("conversation", "show", "cid-nofts-wal-sym", "--account", "NonFtsWalB")
        self.assertEqual(hist["title"], "WAL Updated Non-FTS")
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["SECRET-SMUGGLED-T3"])
        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [sb.root])
        self.assertTrue(cdb.exists())

    def test_08_f4_f5_f6_stop_resume_then_switch_account(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("StopResA", access_token="TOK-SRA")
        acct_b = sb.register_agy_account("StopResB", access_token="TOK-SRB")
        acct_c = sb.register_agy_account("StopResC", access_token="TOK-SRC")
        ws = sb.create_workspace("ws-t3-08")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-sr-sw", workspace_path=ws)

        sid_b = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Run B",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-sr-sw",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.cli_ok("session", "stop", sid_b)
        sb.wait_for_session_state(sid_b, ["stopped"])

        sb.cli_ok("session", "resume", sid_b)
        sb.wait_for_agy_logs(2)
        sb.wait_for_session_state(sid_b, ["working"])

        sw = sb.cli_ok("session", "switch-account", sid_b, acct_c["account_id"])
        sid_c = sw["active_session_id"]
        logs = sb.wait_for_agy_logs(3)
        self.assertEqual(logs[2]["agentcontrol_account_id"], acct_c["account_id"])
        self.assertEqual(logs[2]["conversation_id"], "cid-sr-sw")
        sb.wait_for_session_state(sid_b, ["handed_off"])
        sb.wait_for_session_state(sid_c, ["working"])
        assert_no_secrets_in_tree(acct_c["profile_dir"], ["TOK-SRA", "TOK-SRB"])

    def test_09_f1_f4_f7_ambiguous_label_rejected_while_unique_id_succeeds(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=10.0)
        a1 = sb.register_agy_account("TeamShared", access_token="TOK-TS1")
        a2 = sb.register_agy_account("TeamShared", access_token="TOK-TS2")
        ws = sb.create_workspace("ws-t3-09")
        create_conversation_db(sb.profile_gemini_dir(a1["account_id"]), "cid-ambig-1", workspace_path=ws)

        for cmd in (
            ("conversation", "list", "--account", "TeamShared"),
            ("conversation", "show", "cid-ambig-1", "--account", "TeamShared"),
            ("conversation", "copy", "cid-ambig-1", "--from", "TeamShared", "--to", a2["account_id"]),
        ):
            rc, resp, _ = sb.cli_json(*cmd)
            self.assertNotEqual(rc, 0)
            self.assertFalse(resp["ok"])

        # Explicit IDs succeed end-to-end.
        sb.cli_ok("conversation", "copy", "cid-ambig-1", "--from", a1["account_id"], "--to", a2["account_id"])
        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Explicit ID run",
            "--account-id",
            a2["account_id"],
            "-c",
            "cid-ambig-1",
            "--working-dir",
            str(ws),
        )
        log = sb.wait_for_agy_logs(1)[0]
        self.assertEqual(log["agentcontrol_account_id"], a2["account_id"])

    def test_10_f3_f4_f6_event_store_verify_and_replay_after_cross_account_ops(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        sec_a = "TOK-EV-SECRET-A"
        sec_b = "TOK-EV-SECRET-B"
        acct_a = sb.register_agy_account("EvA", access_token=sec_a)
        acct_b = sb.register_agy_account("EvB", access_token=sec_b)
        ws = sb.create_workspace("ws-t3-10")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-ev-replay", workspace_path=ws)

        sb.cli_ok("conversation", "copy", "cid-ev-replay", "--from", "EvA", "--to", "EvB")
        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Event replay",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-ev-replay",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sid_b = sb.cli_ok("session", "handoff", sid_a, "--account-id", acct_b["account_id"])["successor_session_id"]
        sb.wait_for_agy_logs(2)
        sb.cli_ok("session", "stop", sid_b)
        sb.wait_for_session_state(sid_b, ["stopped"])
        sb.cli_ok("session", "remove", sid_b)

        sb.stop_daemon()
        v_proc = sb.run_cli("events", "verify", "--db", str(sb.db_path), json_mode=True, check=True)
        v_rep = json.loads(v_proc.stdout.strip())
        self.assertTrue(v_rep["is_valid"])
        self.assertEqual(v_rep["gap_count"], 0)

        r_proc = sb.run_cli("events", "replay", "--db", str(sb.db_path), json_mode=True, check=True)
        r_rep = json.loads(r_proc.stdout.strip())
        self.assertTrue(r_rep["success"])
        assert_no_secrets_in_sqlite(sb.db_path, [sec_a, sec_b])


if __name__ == "__main__":
    unittest.main()
