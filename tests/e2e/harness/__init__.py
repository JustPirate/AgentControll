"""Python 3 stdlib E2E test harness for AgentControll."""

from .assertions import (
    assert_allowlist_only_copied,
    assert_mode,
    assert_no_cross_profile_symlinks,
    assert_no_secrets_in_sqlite,
    assert_no_secrets_in_tree,
    assert_real_host_untouched,
    snapshot_host_paths,
)
from .fake_agy import install_fake_agy, install_fake_claude, read_agy_logs
from .fixtures import (
    FORBIDDEN_PROFILE_FILES,
    OpenWalWriter,
    create_conversation_db,
    create_corrupted_conversation_db,
    create_minimal_non_fts_summary_db,
    create_symlink_smuggling_fixture,
    seed_forbidden_profile_files,
)
from .sandbox import Sandbox, find_binaries
from .ws_client import WsClient, WsClosedError, WsHandshakeError

__all__ = [
    "FORBIDDEN_PROFILE_FILES",
    "OpenWalWriter",
    "Sandbox",
    "WsClient",
    "WsClosedError",
    "WsHandshakeError",
    "assert_allowlist_only_copied",
    "assert_mode",
    "assert_no_cross_profile_symlinks",
    "assert_no_secrets_in_sqlite",
    "assert_no_secrets_in_tree",
    "assert_real_host_untouched",
    "create_conversation_db",
    "create_corrupted_conversation_db",
    "create_minimal_non_fts_summary_db",
    "create_symlink_smuggling_fixture",
    "find_binaries",
    "install_fake_agy",
    "install_fake_claude",
    "read_agy_logs",
    "seed_forbidden_profile_files",
    "snapshot_host_paths",
]
