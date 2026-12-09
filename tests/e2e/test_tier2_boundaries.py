"""Tier 2 E2E Tests: Boundary, corner, and negative/security cases across F1..F7 (35 tests)."""

from __future__ import annotations

import json
import os
import sqlite3
import sys
import unittest
from pathlib import Path

_E2E_DIR = Path(__file__).resolve().parent
if str(_E2E_DIR) not in sys.path:
    sys.path.insert(0, str(_E2E_DIR))

from harness import (
    Sandbox,
    WsHandshakeError,
    assert_no_cross_profile_symlinks,
    assert_no_secrets_in_tree,
    assert_real_host_untouched,
    create_conversation_db,
    create_corrupted_conversation_db,
    create_symlink_smuggling_fixture,
    snapshot_host_paths,
)


class Tier2Base(unittest.TestCase):
    def _make_sandbox(self, **kwargs: object) -> Sandbox:
        snap = snapshot_host_paths()
        sb = Sandbox(**kwargs)  # type: ignore[arg-type]
        self.addCleanup(lambda: assert_real_host_untouched(snap))
        self.addCleanup(sb.cleanup)
        return sb


class TestTier2F1DiscoveryBoundaries(Tier2Base):
    """F1 Boundaries (5 tests)."""

    def test_f1_bva_01_empty_host_and_empty_profiles_returns_empty_list(self) -> None:
        sb = self._make_sandbox()
        sb.register_agy_account("EmptyProfile")
        res = sb.cli_ok("conversation", "list")
        self.assertEqual(res["conversations"], [])

        plain_proc = sb.run_cli("conversation", "list", "--plain", check=True)
        self.assertEqual(plain_proc.stdout.strip(), "")

    def test_f1_bva_02_empty_summaries_db_without_tables_handled_cleanly(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("BlankDbAcct")
        gdir = sb.profile_gemini_dir(acct["account_id"])
        gdir.mkdir(parents=True, exist_ok=True)
        conn = sqlite3.connect(str(gdir / "conversation_summaries.db"))
        conn.close()

        res = sb.cli_ok("conversation", "list")
        self.assertEqual(res["conversations"], [])

    def test_f1_bva_03_filter_by_unknown_account_returns_error(self) -> None:
        sb = self._make_sandbox()
        sb.register_agy_account("KnownAcct")
        rc, resp, _ = sb.cli_json("conversation", "list", "--account", "nonexistent-account-xyz")
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])

    def test_f1_bva_04_filter_by_ambiguous_account_label_rejected(self) -> None:
        sb = self._make_sandbox()
        sb.register_agy_account("SharedLabel")
        sb.register_agy_account("SharedLabel")

        rc, resp, _ = sb.cli_json("conversation", "list", "--account", "SharedLabel")
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])

    def test_f1_bva_05_corrupted_or_truncated_db_does_not_crash_discovery(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("CorruptDisc")
        gdir = sb.profile_gemini_dir(acct["account_id"])
        create_conversation_db(gdir, "cid-good-1", title="Good One")
        create_corrupted_conversation_db(gdir, "cid-bad-short", content=b"tiny")

        res = sb.cli_ok("conversation", "list")
        ids = [c["conversation_id"] for c in res["conversations"]]
        self.assertIn("cid-good-1", ids)
        # Daemon remains healthy.
        self.assertEqual(sb.cli_ok("status")["status"], "running")


class TestTier2F2ShowBoundaries(Tier2Base):
    """F2 Boundaries (5 tests)."""

    def test_f2_bva_01_show_nonexistent_conversation_id_returns_error(self) -> None:
        sb = self._make_sandbox()
        sb.register_agy_account("ShowMiss")
        rc, resp, _ = sb.cli_json("conversation", "show", "cid-does-not-exist-999")
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])

    def test_f2_bva_02_show_rejects_traversal_and_invalid_conversation_ids(self) -> None:
        sb = self._make_sandbox()
        sb.register_agy_account("ShowSec")
        bad_ids = [
            "",
            "../etc/passwd",
            "foo/bar",
            "foo\\bar",
            "-leading-dash",
            "has space",
            "a" * 129,
        ]
        for bad in bad_ids:
            resp = sb.ipc_call("conversation.show", {"conversation_id": bad})
            self.assertFalse(resp["ok"], f"Expected rejection for {bad!r}, got {resp}")
            self.assertEqual(resp["error"]["code"], "ValidationError", f"For {bad!r}: {resp}")

    def test_f2_bva_03_show_limit_zero_and_large_limit(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("LimitAcct")
        create_conversation_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "cid-lim-bva",
            turns=[("Q1", "A1"), ("Q2", "A2")],
        )

        r_zero = sb.cli_ok("conversation", "show", "cid-lim-bva", "--limit", "0")
        self.assertEqual(r_zero["turns"], [])

        r_huge = sb.cli_ok("conversation", "show", "cid-lim-bva", "--limit", "999999")
        self.assertEqual(len(r_huge["turns"]), 2)

    def test_f2_bva_04_show_ambiguous_or_unknown_account_rejected(self) -> None:
        sb = self._make_sandbox()
        a1 = sb.register_agy_account("DupShow")
        sb.register_agy_account("DupShow")
        create_conversation_db(sb.profile_gemini_dir(a1["account_id"]), "cid-dup-show")

        rc1, resp1, _ = sb.cli_json("conversation", "show", "cid-dup-show", "--account", "DupShow")
        self.assertNotEqual(rc1, 0)
        self.assertFalse(resp1["ok"])

        rc2, resp2, _ = sb.cli_json("conversation", "show", "cid-dup-show", "--account", "MissingShow")
        self.assertNotEqual(rc2, 0)
        self.assertFalse(resp2["ok"])

    def test_f2_bva_05_show_conversation_with_zero_turns_and_no_brain(self) -> None:
        sb = self._make_sandbox()
        acct = sb.register_agy_account("EmptyTurns")
        create_conversation_db(
            sb.profile_gemini_dir(acct["account_id"]),
            "cid-empty-turns",
            title="Zero Turns",
            turns=[],
        )
        res = sb.cli_ok("conversation", "show", "cid-empty-turns", "--account", acct["account_id"])
        self.assertEqual(res["conversation_id"], "cid-empty-turns")
        self.assertEqual(res["turns"], [])


class TestTier2F3CopyBoundaries(Tier2Base):
    """F3 Boundaries (5 tests)."""

    def test_f3_bva_01_copy_overwrite_false_preserves_existing_target(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("OvSrc")
        acct_b = sb.register_agy_account("OvDst")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        create_conversation_db(g_a, "cid-ov-1", title="Source Title")
        create_conversation_db(g_b, "cid-ov-1", title="Target Preserved Title")

        res = sb.cli_ok("conversation", "copy", "cid-ov-1", "--from", "OvSrc", "--to", "OvDst")
        self.assertTrue(res["already_present"])

        conn = sqlite3.connect(f"file:{g_b / 'conversation_summaries.db'}?mode=ro", uri=True)
        try:
            row = conn.execute(
                "SELECT title FROM conversation_summaries WHERE conversation_id = 'cid-ov-1'"
            ).fetchone()
            self.assertEqual(row[0], "Target Preserved Title")
        finally:
            conn.close()

    def test_f3_bva_02_copy_same_source_and_target_account_never_corrupts(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("SelfCopy")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        create_conversation_db(g_a, "cid-self-copy", turns=[("Keep", "Me")])

        # Either clean no-op (already_present=True) or structured rejection, never data loss.
        rc, resp, _ = sb.cli_json(
            "conversation", "copy", "cid-self-copy", "--from", "SelfCopy", "--to", "SelfCopy"
        )
        if rc == 0:
            self.assertTrue(resp["ok"])
        else:
            self.assertFalse(resp["ok"])

        hist = sb.cli_ok("conversation", "show", "cid-self-copy", "--account", acct_a["account_id"])
        self.assertEqual(hist["turns"][0]["user_body"], "Keep")

    def test_f3_bva_03_copy_unknown_or_ambiguous_target_account_rejected(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("CopySrcValid")
        dup_1 = sb.register_agy_account("DupCopyTgt")
        dup_2 = sb.register_agy_account("DupCopyTgt")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-bad-tgt")

        rc1, resp1, _ = sb.cli_json(
            "conversation", "copy", "cid-bad-tgt", "--from", "CopySrcValid", "--to", "nonexistent-target-xyz"
        )
        self.assertNotEqual(rc1, 0)
        self.assertFalse(resp1["ok"])

        rc2, resp2, _ = sb.cli_json(
            "conversation", "copy", "cid-bad-tgt", "--from", "CopySrcValid", "--to", "DupCopyTgt"
        )
        self.assertNotEqual(rc2, 0)
        self.assertFalse(resp2["ok"])
        self.assertFalse((sb.profile_gemini_dir(dup_1["account_id"]) / "conversations" / "cid-bad-tgt.db").exists())
        self.assertFalse((sb.profile_gemini_dir(dup_2["account_id"]) / "conversations" / "cid-bad-tgt.db").exists())

    def test_f3_bva_04_copy_corrupted_source_db_rejected_no_broken_target(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("BadDbSrc")
        acct_b = sb.register_agy_account("BadDbDst")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])
        create_corrupted_conversation_db(g_a, "cid-corrupt-src", content=b"BAD_MAGIC_BYTES_123")

        rc, resp, _ = sb.cli_json(
            "conversation", "copy", "cid-corrupt-src", "--from", "BadDbSrc", "--to", "BadDbDst"
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertFalse((g_b / "conversations" / "cid-corrupt-src.db").exists())

    def test_f3_bva_05_copy_rejects_path_traversal_and_invalid_cids(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("TravSrc")
        acct_b = sb.register_agy_account("TravDst")

        for bad in ("../escape", "-flag", "x" * 129, "a/b"):
            resp = sb.ipc_call(
                "conversation.share",
                {
                    "conversation_id": bad,
                    "source_account_id": acct_a["account_id"],
                    "target_account_id": acct_b["account_id"],
                },
            )
            self.assertFalse(resp["ok"], f"Expected failure for {bad!r}")
            self.assertEqual(resp["error"]["code"], "ValidationError", resp)


class TestTier2F4ResumeBoundaries(Tier2Base):
    """F4 Boundaries (5 tests)."""

    def test_f4_bva_01_run_missing_conversation_id_fails_without_spawning_agy(self) -> None:
        sb = self._make_sandbox()
        acct_b = sb.register_agy_account("NoSpawnB")
        ws = sb.create_workspace("ws-f4-b1")

        rc, resp, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Should fail",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-nonexistent-999",
            "--working-dir",
            str(ws),
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertEqual(sb.read_agy_logs(), [])

    def test_f4_bva_02_run_corrupted_source_conversation_db_fails_no_spawn(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("CorruptRunA")
        acct_b = sb.register_agy_account("CorruptRunB")
        ws = sb.create_workspace("ws-f4-b2")
        create_corrupted_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-corrupt-run")

        rc, resp, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Corrupt resume",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-corrupt-run",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertEqual(sb.read_agy_logs(), [])

    def test_f4_bva_03_run_nonexistent_working_dir_rejected(self) -> None:
        sb = self._make_sandbox()
        acct_b = sb.register_agy_account("BadDirB")
        missing_dir = sb.root / "does_not_exist_dir"

        rc, resp, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Missing cwd",
            "--account-id",
            acct_b["account_id"],
            "--working-dir",
            str(missing_dir),
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertEqual(sb.read_agy_logs(), [])

    def test_f4_bva_04_run_relative_working_dir_rejected(self) -> None:
        sb = self._make_sandbox()
        acct_b = sb.register_agy_account("RelDirB")

        rc, resp, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Relative cwd",
            "--account-id",
            acct_b["account_id"],
            "--working-dir",
            "relative/subdir",
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["error"]["code"], "ValidationError")
        self.assertEqual(sb.read_agy_logs(), [])

    def test_f4_bva_05_run_disabled_or_non_agy_target_account_rejected(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("SrcOk")
        acct_dis = sb.register_agy_account("DisabledTgt")
        acct_mock = sb.register_non_agy_account("MockTgt", provider="mock", agent_types="mock")
        ws = sb.create_workspace("ws-f4-b5")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-tgt-check", workspace_path=ws)

        sb.cli_ok("account", "disable", acct_dis["account_id"])
        rc1, r1, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Disabled target",
            "--account-id",
            acct_dis["account_id"],
            "-c",
            "cid-tgt-check",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        self.assertNotEqual(rc1, 0)
        self.assertFalse(r1["ok"])

        rc2, r2, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Mock target",
            "--account-id",
            acct_mock["account_id"],
            "-c",
            "cid-tgt-check",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        self.assertNotEqual(rc2, 0)
        self.assertFalse(r2["ok"])
        self.assertEqual(sb.read_agy_logs(), [])


class TestTier2F5HandoffBoundaries(Tier2Base):
    """F5 Boundaries (5 tests)."""

    def test_f5_bva_01_switch_account_to_same_account_preserves_working_session(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("SameSwA")
        ws = sb.create_workspace("ws-f5-b1")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-same-sw", workspace_path=ws)

        sid = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Same switch",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-same-sw",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid, ["working"])

        rc, resp, _ = sb.cli_json("session", "switch-account", sid, acct_a["account_id"])
        if rc == 0:
            self.assertTrue(resp["ok"], resp)
            active_id = resp["result"].get("active_session_id") or resp["result"].get("session_id")
            self.assertTrue(active_id, resp)
            if active_id != sid:
                # GenericPtyAdapter uses AccountSwitchMode::RequiresRestart, so same-account
                # switch hands off `sid` ("handed_off") to a working successor on `acct_a`.
                sb.wait_for_agy_logs(2)
                sb.wait_for_session_state(sid, ["handed_off"])
            active_sess = sb.wait_for_session_state(active_id, ["working"])
            self.assertEqual(active_sess["account_id"], acct_a["account_id"])
            self.assertEqual(active_sess["state"], "working")
            sb.cli_ok("session", "stop", active_id)
            sb.wait_for_session_state(active_id, ["stopped"])
        else:
            self.assertFalse(resp["ok"], resp)
            sess = sb.get_session(sid)
            self.assertEqual(sess["state"], "working")
            sb.cli_ok("session", "stop", sid)
            sb.wait_for_session_state(sid, ["stopped"])

    def test_f5_bva_02_switch_account_to_disabled_or_full_cap_keeps_predecessor_working(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("KeepPreA")
        acct_b = sb.register_agy_account("BusyOrDisB", concurrency_cap=1)
        ws = sb.create_workspace("ws-f5-b2")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-keep-pre", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Keep running",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-keep-pre",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        # Disabled target
        sb.cli_ok("account", "disable", acct_b["account_id"])
        rc1, resp1, _ = sb.cli_json("session", "switch-account", sid_a, acct_b["account_id"])
        self.assertNotEqual(rc1, 0)
        self.assertFalse(resp1["ok"])
        self.assertEqual(sb.get_session(sid_a)["state"], "working")

        # Enabled but at concurrency cap=1
        sb.cli_ok("account", "enable", acct_b["account_id"])
        sb.cli_ok(
            "session",
            "run",
            "--task",
            "Fill cap",
            "--account-id",
            acct_b["account_id"],
            "--working-dir",
            str(ws),
        )
        sb.wait_for_agy_logs(2)
        rc2, resp2, _ = sb.cli_json("session", "switch-account", sid_a, acct_b["account_id"])
        self.assertNotEqual(rc2, 0)
        self.assertFalse(resp2["ok"])
        self.assertEqual(sb.get_session(sid_a)["state"], "working")

    def test_f5_bva_03_handoff_no_other_eligible_account_keeps_predecessor_working(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("OnlyEligibleA")
        sb.register_non_agy_account("IncompatibleMock", provider="mock", agent_types="mock")
        ws = sb.create_workspace("ws-f5-b3")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-no-other", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "No other acct",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-no-other",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        rc, resp, _ = sb.cli_json("session", "handoff", sid_a)
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertEqual(sb.get_session(sid_a)["state"], "working")

    def test_f5_bva_04_handoff_on_stopped_session_rejected(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("StoppedHoA")
        acct_b = sb.register_agy_account("StoppedHoB")
        ws = sb.create_workspace("ws-f5-b4")

        sid = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Stop then handoff",
            "--account-id",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.cli_ok("session", "stop", sid)
        sb.wait_for_session_state(sid, ["stopped"])

        rc, resp, _ = sb.cli_json("session", "handoff", sid, "--account-id", acct_b["account_id"])
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])

    def test_f5_bva_05_handoff_preflight_catches_missing_conversation_before_stopping_source(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("PreflightA")
        acct_b = sb.register_agy_account("PreflightB")
        ws = sb.create_workspace("ws-f5-b5")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        cdb = create_conversation_db(g_a, "cid-vanish", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Preflight test",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-vanish",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid_a, ["working"])

        # Remove conversation DB so preflight on B fails.
        cdb.unlink()
        rc, resp, _ = sb.cli_json("session", "handoff", sid_a, "--account-id", acct_b["account_id"])
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        # Critical invariant: predecessor A MUST still be working!
        self.assertEqual(sb.get_session(sid_a)["state"], "working")


class TestTier2F6IsolationAndRemovalBoundaries(Tier2Base):
    """F6 Boundaries (5 tests)."""

    def test_f6_bva_01_account_remove_blocked_while_session_active(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("InUseA")
        ws = sb.create_workspace("ws-f6-b1")

        sid = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Active blocks removal",
            "--account-id",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)
        sb.wait_for_session_state(sid, ["working"])

        proc = sb.run_cli("account", "remove", acct_a["account_id"], "--yes", check=False)
        self.assertNotEqual(proc.returncode, 0)
        resp = sb.ipc_call("account.remove", {"account_id": acct_a["account_id"]})
        self.assertFalse(resp["ok"])
        self.assertEqual(resp["error"]["code"], "AccountInUse")
        self.assertTrue(Path(acct_a["credential_path"]).exists())

    def test_f6_bva_02_account_remove_ambiguous_label_blocked(self) -> None:
        sb = self._make_sandbox()
        a1 = sb.register_agy_account("AmbigRem")
        a2 = sb.register_agy_account("AmbigRem")

        proc = sb.run_cli("account", "remove", "AmbigRem", "--yes", check=False)
        self.assertNotEqual(proc.returncode, 0)
        accounts = sb.cli_ok("account", "list")["accounts"]
        ids = {a["id"] for a in accounts}
        self.assertIn(a1["account_id"], ids)
        self.assertIn(a2["account_id"], ids)

    def test_f6_bva_03_expired_credential_without_refresh_token_rejected_on_resume(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("ValidSrc")
        # Register with a valid future expiry first so registration succeeds, then expire on disk
        # before `session run` so launch-time credential validation is exercised.
        acct_exp = sb.register_agy_account("ExpiredTgt")
        cred_path = Path(acct_exp["credential_path"])
        cred_payload = json.loads(cred_path.read_text(encoding="utf-8"))
        cred_payload["credential_data"]["token"]["refresh_token"] = ""
        cred_payload["credential_data"]["token"]["expiry"] = "2020-01-01T00:00:00Z"
        cred_path.write_text(json.dumps(cred_payload, indent=2), encoding="utf-8")
        os.chmod(cred_path, 0o600)

        ws = sb.create_workspace("ws-f6-b3")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-exp-cred", workspace_path=ws)

        rc, resp, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Expired target",
            "--account-id",
            acct_exp["account_id"],
            "-c",
            "cid-exp-cred",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(resp["ok"])
        self.assertEqual(sb.read_agy_logs(), [])

    def test_f6_bva_04_non_alnum_credential_ref_rejected(self) -> None:
        sb = self._make_sandbox()
        for bad_ref in ("ref:agy:bad-id", "ref:agy:bad_id", "ref:agy:../x", "ref:agy:"):
            resp = sb.ipc_call(
                "account.register",
                {
                    "label": "BadRef",
                    "provider": "agy",
                    "agent_types": ["agy"],
                    "credential_ref": bad_ref,
                    "concurrency_cap": 2,
                    "tags": [],
                },
            )
            self.assertFalse(resp["ok"], f"Expected InvalidCredential for {bad_ref!r}")
            self.assertEqual(resp["error"]["code"], "InvalidCredential")

    def test_f6_bva_05_remove_old_account_succeeds_after_handoff_target_stays_working(self) -> None:
        sb = self._make_sandbox(agy_sleep_secs=15.0)
        acct_a = sb.register_agy_account("HandOldA", access_token="TOK-OLD-A")
        acct_b = sb.register_agy_account("HandNewB", access_token="TOK-NEW-B")
        ws = sb.create_workspace("ws-f6-b5")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-rem-after-ho", workspace_path=ws)

        sid_a = sb.cli_ok(
            "session",
            "run",
            "--task",
            "Remove after handoff",
            "--account-id",
            acct_a["account_id"],
            "-c",
            "cid-rem-after-ho",
            "--working-dir",
            str(ws),
        )["session_id"]
        sb.wait_for_agy_logs(1)

        ho = sb.cli_ok("session", "handoff", sid_a, "--account-id", acct_b["account_id"])
        sid_b = ho["successor_session_id"]
        sb.wait_for_agy_logs(2)
        sb.wait_for_session_state(sid_b, ["working"])

        sb.run_cli("account", "remove", acct_a["account_id"], "--yes", check=True)
        self.assertFalse(acct_a["profile_dir"].exists())
        self.assertEqual(sb.get_session(sid_b)["state"], "working")
        assert_no_secrets_in_tree(acct_b["profile_dir"], ["TOK-OLD-A"])


class TestTier2F7SecurityAndValidationBoundaries(Tier2Base):
    """F7 Boundaries (5 tests)."""

    def test_f7_bva_01_ws_unauthenticated_inband_denied_until_auth(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("InBandA")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-inband")

        with sb.ws_connect(auth_mode="none") as ws:
            for cmd, params in (
                ("conversation.list", {}),
                ("conversation.show", {"conversation_id": "cid-inband"}),
                ("conversation.share", {"conversation_id": "cid-inband", "target_account_id": acct_a["account_id"]}),
            ):
                r = ws.rpc(cmd, params)
                self.assertFalse(r["ok"])
                self.assertEqual(r["error"]["code"], "Unauthorized")

            self.assertTrue(ws.auth(sb.READ_TOKEN)["ok"])
            self.assertTrue(ws.rpc("conversation.show", {"conversation_id": "cid-inband"})["ok"])

    def test_f7_bva_02_ws_invalid_token_rejected_across_all_auth_modes(self) -> None:
        sb = self._make_sandbox()
        with self.assertRaises(WsHandshakeError) as h1:
            sb.ws_connect(auth_mode="header", token="bad-header-tok")
        self.assertEqual(h1.exception.status_code, 401)

        with self.assertRaises(WsHandshakeError) as h2:
            sb.ws_connect(auth_mode="query", token="bad-query-tok")
        self.assertEqual(h2.exception.status_code, 401)

        with sb.ws_connect(auth_mode="none") as ws:
            r = ws.auth("bad-inband-tok")
            self.assertFalse(r["ok"])
            self.assertEqual(r["error"]["code"], "Unauthorized")

    def test_f7_bva_03_ws_read_token_denied_all_mutating_conversation_and_session_cmds(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("ReadMutA")
        acct_b = sb.register_agy_account("ReadMutB")
        create_conversation_db(sb.profile_gemini_dir(acct_a["account_id"]), "cid-read-mut")

        mutating_calls = [
            ("conversation.share", {"conversation_id": "cid-read-mut", "target_account_id": acct_b["account_id"]}),
            ("conversation.copy", {"conversation_id": "cid-read-mut", "target_account_id": acct_b["account_id"]}),
            ("conversation.import", {"conversation_id": "cid-read-mut", "target_account_id": acct_b["account_id"]}),
            ("session.run", {"task_description": "x", "account_id": acct_b["account_id"]}),
            ("session.handoff", {"session_id": "01DUMMY", "target_account_id": acct_b["account_id"]}),
            ("session.switch_account", {"session_id": "01DUMMY", "target_account_id": acct_b["account_id"]}),
        ]
        with sb.ws_connect(auth_mode="header", token=sb.READ_TOKEN) as ws:
            for cmd, params in mutating_calls:
                r = ws.rpc(cmd, params)
                self.assertFalse(r["ok"], f"Read token must not allow {cmd}")
                self.assertEqual(r["error"]["code"], "PermissionDenied", f"{cmd}: {r}")

    def test_f7_bva_04_symlink_conversation_db_rejected_on_copy_and_resume(self) -> None:
        sb = self._make_sandbox()
        acct_a = sb.register_agy_account("SymDbSrc")
        acct_b = sb.register_agy_account("SymDbDst")
        ws = sb.create_workspace("ws-f7-b4")
        g_a = sb.profile_gemini_dir(acct_a["account_id"])
        g_b = sb.profile_gemini_dir(acct_b["account_id"])

        # Real SQLite DB stored outside profile, symlinked into profile A's conversations/
        outside_db = sb.root / "outside_real.db"
        conn = sqlite3.connect(str(outside_db))
        conn.execute("CREATE TABLE leak (secret TEXT)")
        conn.execute("INSERT INTO leak VALUES ('SYMLINK-DB-SECRET')")
        conn.commit()
        conn.close()

        create_conversation_db(g_a, "cid-sym-db", workspace_path=ws)
        (g_a / "conversations" / "cid-sym-db.db").unlink()
        create_symlink_smuggling_fixture(
            g_a,
            "cid-sym-db",
            outside_db,
            symlink_brain=False,
            symlink_annotations=False,
            symlink_db=True,
        )

        rc1, resp1, _ = sb.cli_json(
            "conversation", "copy", "cid-sym-db", "--from", "SymDbSrc", "--to", "SymDbDst"
        )
        self.assertNotEqual(rc1, 0)
        self.assertFalse(resp1["ok"])
        self.assertFalse((g_b / "conversations" / "cid-sym-db.db").exists())
        assert_no_cross_profile_symlinks(acct_b["profile_dir"], [sb.root])

        rc2, resp2, _ = sb.cli_json(
            "session",
            "run",
            "--task",
            "Symlink db resume",
            "--account-id",
            acct_b["account_id"],
            "-c",
            "cid-sym-db",
            "--from-account",
            acct_a["account_id"],
            "--working-dir",
            str(ws),
        )
        self.assertNotEqual(rc2, 0)
        self.assertFalse(resp2["ok"])
        self.assertEqual(sb.read_agy_logs(), [])

    def test_f7_bva_05_malformed_json_on_ipc_and_ws_keeps_daemon_healthy(self) -> None:
        sb = self._make_sandbox()
        bad_ipc = sb.ipc_raw_line("{not valid json")
        self.assertFalse(bad_ipc["ok"])
        self.assertEqual(bad_ipc["error"]["code"], "ValidationError")

        with sb.ws_connect(auth_mode="header", token=sb.ADMIN_TOKEN) as ws:
            ws.send_text("{broken ws json")
            import json
            bad_ws = json.loads(ws.recv_text())
            self.assertFalse(bad_ws["ok"])
            self.assertEqual(bad_ws["error"]["code"], "ValidationError")

            ok_ws = ws.rpc("daemon.status")
            self.assertTrue(ok_ws["ok"])


if __name__ == "__main__":
    unittest.main()
