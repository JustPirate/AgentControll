"""Isolated per-test Sandbox for AgentControll opaque-box E2E tests."""

from __future__ import annotations

import base64
import json
import os
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import uuid
from pathlib import Path
from typing import Any, Callable, Sequence

from .fake_agy import install_fake_agy, install_fake_claude, read_agy_logs, wait_for_agy_logs
from .ws_client import WsClient

REPO_ROOT = Path(__file__).resolve().parents[3]

_STRIP_ENV_PREFIXES = (
    "AC_",
    "AGY_",
    "ANTIGRAVITY_",
    "XDG_",
    "AGENTCONTROL_",
    "GEMINI_",
    "GOOGLE_",
)


def _find_binary(name: str, env_override: str) -> Path:
    explicit = os.environ.get(env_override, "").strip()
    if explicit:
        p = Path(explicit)
        if p.is_file() and os.access(p, os.X_OK):
            return p
        raise FileNotFoundError(f"{env_override}={explicit} is not an executable file")

    candidates: list[Path] = []
    cargo_target = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if cargo_target:
        candidates.append(Path(cargo_target) / "debug" / name)
    candidates.append(Path.home() / ".cache" / "ac-target" / "debug" / name)
    candidates.append(REPO_ROOT / "target" / "debug" / name)

    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return c
    raise FileNotFoundError(
        f"Could not find executable '{name}' in {[str(c) for c in candidates]}"
    )


def find_binaries() -> tuple[Path, Path]:
    """Locate `(ac_bin, agentcontrold_bin)`."""
    return _find_binary("ac", "AC_BIN"), _find_binary("agentcontrold", "AGENTCONTROLD_BIN")


def _alloc_ephemeral_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _make_id_token(email: str) -> str:
    hdr = _b64url(json.dumps({"alg": "none", "typ": "JWT"}).encode("utf-8"))
    payload = _b64url(json.dumps({"email": email}).encode("utf-8"))
    return f"{hdr}.{payload}.sig"


class Sandbox:
    """Self-contained isolated environment and daemon manager for one E2E test."""

    READ_TOKEN = "read-tok-e2e"
    WRITE_TOKEN = "write-tok-e2e"
    ADMIN_TOKEN = "admin-tok-e2e"

    def __init__(
        self,
        *,
        agy_sleep_secs: float = 15.0,
        ws_enabled: bool = True,
        auto_start: bool = True,
    ) -> None:
        self.ac_bin, self.daemon_bin = find_binaries()
        self.root = Path(tempfile.mkdtemp(prefix="ac-e2e-"))
        self._cleanups: list[Callable[[], None]] = []
        self._acct_seq = 0
        self._ws_enabled = ws_enabled
        self._daemon_proc: subprocess.Popen[bytes] | None = None
        self._daemon_log_fp: Any = None

        self.home_dir = self.root / "home"
        self.config_root = self.root / "config"
        self.data_root = self.root / "data"
        self.cache_root = self.root / "cache"
        self.run_dir = self.root / "run"
        self.bin_dir = self.root / "bin"
        self.agy_log_dir = self.root / "agy_logs"
        self.ws_root = self.root / "ws"
        self.default_ws = self.ws_root / "default"

        for d in (
            self.home_dir,
            self.config_root,
            self.data_root,
            self.cache_root,
            self.run_dir,
            self.bin_dir,
            self.agy_log_dir,
            self.default_ws,
        ):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o700)

        self.ac_config_dir = self.config_root / "agentcontrol"
        self.credentials_dir = self.ac_config_dir / "credentials"
        self.profiles_dir = self.ac_config_dir / "profiles"
        self.ac_data_dir = self.data_root / "agentcontrol"
        for d in (self.ac_config_dir, self.credentials_dir, self.profiles_dir, self.ac_data_dir):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o700)

        self.socket_path = self.run_dir / "agentcontrol.sock"
        if len(str(self.socket_path).encode("utf-8")) >= 107:
            raise AssertionError(f"Unix socket path exceeds 107 bytes: {self.socket_path}")

        self.config_path = self.ac_config_dir / "config.toml"
        self.db_path = self.ac_data_dir / "events.db"
        self.accounts_db_path = self.ac_data_dir / "accounts.db"
        self.ws_tokens_path = self.ac_config_dir / "ws_tokens.txt"
        self.daemon_log_path = self.root / "daemon.log"

        self.fake_agy_path = install_fake_agy(self.bin_dir)
        self.fake_claude_path = install_fake_claude(self.bin_dir)

        self.ws_port = _alloc_ephemeral_port()
        self.ws_bind_addr = f"127.0.0.1:{self.ws_port}"

        self._write_ws_tokens()
        self._write_config(ws_enabled=ws_enabled)

        base_path_parts = [
            str(self.bin_dir),
            str(self.daemon_bin.parent),
            str(self.ac_bin.parent),
            os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ]
        clean_env: dict[str, str] = {}
        for k, v in os.environ.items():
            if any(k.startswith(pref) for pref in _STRIP_ENV_PREFIXES):
                continue
            clean_env[k] = v

        clean_env.update(
            {
                "PATH": ":".join(dict.fromkeys(base_path_parts)),
                "HOME": str(self.home_dir),
                "XDG_CONFIG_HOME": str(self.config_root),
                "XDG_DATA_HOME": str(self.data_root),
                "XDG_CACHE_HOME": str(self.cache_root),
                "XDG_RUNTIME_DIR": str(self.run_dir),
                "AC_CONFIG": str(self.config_path),
                "AC_SOCKET": str(self.socket_path),
                "ANTIGRAVITY_BIN": str(self.fake_agy_path),
                "CLAUDE_CODE_BIN": str(self.fake_claude_path),
                "GEMINI_API_KEY": "AMBIENT-GEMINI-SECRET",
                "GOOGLE_API_KEY": "AMBIENT-GOOGLE-SECRET",
                "GOOGLE_APPLICATION_CREDENTIALS": "/nonexistent/ambient-creds.json",
                "GOOGLE_GENAI_USE_VERTEXAI": "true",
                "GOOGLE_CLOUD_ACCESS_TOKEN": "AMBIENT-GCLOUD-TOKEN",
                "AC_LOG": "info",
                "AC_E2E_LOG_DIR": str(self.agy_log_dir),
                "AC_E2E_SLEEP_SECS": str(agy_sleep_secs),
            }
        )
        self.env = clean_env

        if auto_start:
            try:
                self.start_daemon(ws_enabled=ws_enabled)
            except Exception:
                self.cleanup()
                raise

    def __enter__(self) -> "Sandbox":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.cleanup()

    def register_cleanup(self, fn: Callable[[], None]) -> None:
        self._cleanups.append(fn)

    def _write_ws_tokens(self) -> None:
        self.ws_tokens_path.write_text(
            f"# E2E WS tokens\n"
            f"{self.READ_TOKEN}:read\n"
            f"{self.WRITE_TOKEN}:write\n"
            f"{self.ADMIN_TOKEN}:admin\n",
            encoding="utf-8",
        )
        os.chmod(self.ws_tokens_path, 0o600)

    def _write_config(self, *, ws_enabled: bool) -> None:
        self.config_path.write_text(
            f'db_path = "{self.db_path}"\n'
            f'socket_path = "{self.socket_path}"\n'
            f'log_level = "info"\n'
            f'ws_enabled = {"true" if ws_enabled else "false"}\n'
            f'ws_bind_addr = "{self.ws_bind_addr}"\n'
            f'ws_auth_token_path = "{self.ws_tokens_path}"\n'
            f'web_enabled = false\n',
            encoding="utf-8",
        )
        os.chmod(self.config_path, 0o600)

    def host_gemini_dir(self) -> Path:
        return self.home_dir / ".gemini" / "antigravity-cli"

    def profile_dir(self, account_id: str) -> Path:
        return self.profiles_dir / account_id

    def profile_gemini_dir(self, account_id: str) -> Path:
        return self.profile_dir(account_id) / ".gemini" / "antigravity-cli"

    def create_workspace(self, name: str) -> Path:
        ws = self.ws_root / name
        ws.mkdir(parents=True, exist_ok=True)
        return ws

    def start_daemon(
        self,
        *,
        ws_enabled: bool | None = None,
        extra_env: dict[str, str] | None = None,
        timeout: float = 10.0,
    ) -> None:
        if self._daemon_proc is not None and self._daemon_proc.poll() is None:
            raise RuntimeError("Daemon already running in this Sandbox")
        if ws_enabled is not None:
            self._ws_enabled = ws_enabled
            self._write_config(ws_enabled=ws_enabled)

        env = dict(self.env)
        if extra_env:
            env.update(extra_env)

        self._daemon_log_fp = open(self.daemon_log_path, "ab")
        self._daemon_proc = subprocess.Popen(
            [str(self.daemon_bin)],
            env=env,
            cwd=str(self.root),
            stdin=subprocess.DEVNULL,
            stdout=self._daemon_log_fp,
            stderr=subprocess.STDOUT,
        )

        deadline = time.monotonic() + timeout
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            if self._daemon_proc.poll() is not None:
                log_tail = self.read_daemon_log()[-2000:]
                raise RuntimeError(
                    f"agentcontrold exited early (rc={self._daemon_proc.returncode}):\n{log_tail}"
                )
            try:
                if self.socket_path.exists():
                    resp = self.ipc_call("daemon.status", {}, timeout=1.0)
                    if resp.get("ok"):
                        if self._ws_enabled:
                            with socket.create_connection(("127.0.0.1", self.ws_port), timeout=1.0):
                                pass
                        return
            except Exception as exc:
                last_err = exc
            time.sleep(0.05)
        log_tail = self.read_daemon_log()[-2000:]
        raise TimeoutError(
            f"Timed out waiting for agentcontrold readiness ({last_err}):\n{log_tail}"
        )

    def stop_daemon(self, *, timeout: float = 5.0) -> int | None:
        proc = self._daemon_proc
        if proc is None:
            return None
        rc = proc.poll()
        if rc is None:
            proc.send_signal(signal.SIGTERM)
            try:
                rc = proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                proc.kill()
                rc = proc.wait(timeout=2.0)
        self._daemon_proc = None
        if self._daemon_log_fp is not None:
            try:
                self._daemon_log_fp.close()
            finally:
                self._daemon_log_fp = None
        return rc

    def read_daemon_log(self) -> str:
        if not self.daemon_log_path.exists():
            return ""
        return self.daemon_log_path.read_text(encoding="utf-8", errors="replace")

    def cleanup(self) -> None:
        while self._cleanups:
            fn = self._cleanups.pop()
            try:
                fn()
            except Exception:
                pass
        try:
            self.stop_daemon()
        finally:
            shutil.rmtree(self.root, ignore_errors=True)

    def run_cli(
        self,
        *args: str,
        json_mode: bool = False,
        check: bool = False,
        timeout: float = 15.0,
        env_overrides: dict[str, str] | None = None,
        use_socket_flag: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [str(self.ac_bin)]
        if use_socket_flag:
            cmd.extend(["--socket", str(self.socket_path)])
        if json_mode:
            cmd.append("--json")
        cmd.extend(args)

        env = dict(self.env)
        if env_overrides:
            env.update(env_overrides)

        proc = subprocess.run(
            cmd,
            env=env,
            cwd=str(self.default_ws),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if check and proc.returncode != 0:
            raise AssertionError(
                f"CLI command failed (rc={proc.returncode}): {' '.join(cmd)}\n"
                f"STDOUT: {proc.stdout}\nSTDERR: {proc.stderr}"
            )
        return proc

    def cli_json(
        self,
        *args: str,
        timeout: float = 15.0,
        env_overrides: dict[str, str] | None = None,
    ) -> tuple[int, dict[str, Any], str]:
        """Run `ac --json ...` and return `(returncode, parsed_json, stderr)`."""
        proc = self.run_cli(
            *args,
            json_mode=True,
            check=False,
            timeout=timeout,
            env_overrides=env_overrides,
        )
        out = proc.stdout.strip()
        if not out:
            raise AssertionError(
                f"Expected JSON on stdout for {' '.join(args)} (rc={proc.returncode}), "
                f"got empty stdout. STDERR: {proc.stderr}"
            )
        last_line = out.splitlines()[-1]
        return proc.returncode, json.loads(last_line), proc.stderr

    def cli_ok(
        self,
        *args: str,
        timeout: float = 15.0,
        env_overrides: dict[str, str] | None = None,
    ) -> dict[str, Any]:
        """Run `ac --json ...`, assert rc == 0 and `ok == True`, and return `result`."""
        rc, resp, stderr = self.cli_json(*args, timeout=timeout, env_overrides=env_overrides)
        if rc != 0 or not resp.get("ok"):
            raise AssertionError(
                f"CLI expected ok=True for {' '.join(args)} (rc={rc}): resp={resp}, stderr={stderr}"
            )
        return dict(resp.get("result") or {})

    def ipc_call(
        self,
        cmd: str,
        params: dict[str, Any] | None = None,
        *,
        req_id: str = "ipc-1",
        version: int = 1,
        timeout: float = 10.0,
    ) -> dict[str, Any]:
        payload = {
            "v": version,
            "id": req_id,
            "cmd": cmd,
            "params": {} if params is None else params,
        }
        return self.ipc_raw_line(json.dumps(payload), timeout=timeout)

    def ipc_raw_line(self, raw_line: str, *, timeout: float = 10.0) -> dict[str, Any]:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(str(self.socket_path))
            s.sendall((raw_line.rstrip("\n") + "\n").encode("utf-8"))
            chunks = bytearray()
            while True:
                data = s.recv(65536)
                if not data:
                    break
                chunks.extend(data)
                if b"\n" in chunks:
                    break
        line = bytes(chunks).split(b"\n", 1)[0].decode("utf-8")
        return json.loads(line)

    def ws_connect(
        self,
        *,
        auth_mode: str = "header",
        token: str | None = None,
        timeout: float = 10.0,
    ) -> WsClient:
        if token is None:
            token = self.ADMIN_TOKEN
        if auth_mode == "header":
            return WsClient("127.0.0.1", self.ws_port, bearer_token=token, timeout=timeout)
        if auth_mode == "query":
            return WsClient("127.0.0.1", self.ws_port, query_token=token, timeout=timeout)
        if auth_mode == "none":
            return WsClient("127.0.0.1", self.ws_port, timeout=timeout)
        raise ValueError(f"Unsupported auth_mode: {auth_mode}")

    def write_agy_credential_file(
        self,
        *,
        label: str,
        alnum_id: str | None = None,
        access_token: str | None = None,
        refresh_token: str | None = None,
        email: str | None = None,
        expiry: str = "2099-01-01T00:00:00Z",
    ) -> dict[str, str]:
        self._acct_seq += 1
        if alnum_id is None:
            uid_part = uuid.uuid4().hex[:8]
            alnum_id = f"e2e{self._acct_seq}{uid_part}"
        if access_token is None:
            access_token = f"SECRET-ACCESS-{alnum_id}"
        if refresh_token is None:
            refresh_token = f"SECRET-REFRESH-{alnum_id}"
        if email is None:
            email = f"{alnum_id}@example.test"
        id_token = _make_id_token(email)

        cred_path = self.credentials_dir / f"agy_{alnum_id}.json"
        payload = {
            "version": 2,
            "id": alnum_id,
            "provider": "agy",
            "label": label,
            "credential_type": "antigravity_oauth",
            "source": "browser_login",
            "email": email,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "credential_data": {
                "token": {
                    "access_token": access_token,
                    "token_type": "Bearer",
                    "refresh_token": refresh_token,
                    "expiry": expiry,
                },
                "auth_method": "consumer",
                "id_token": id_token,
            },
        }
        cred_path.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        os.chmod(cred_path, 0o600)
        return {
            "cred_id": alnum_id,
            "credential_ref": f"ref:agy:{alnum_id}",
            "credential_path": str(cred_path),
            "access_token": access_token,
            "refresh_token": refresh_token,
            "id_token": id_token,
            "email": email,
        }

    def register_agy_account(
        self,
        label: str,
        *,
        alnum_id: str | None = None,
        access_token: str | None = None,
        refresh_token: str | None = None,
        email: str | None = None,
        concurrency_cap: int = 2,
        tags: Sequence[str] = ("e2e",),
        expiry: str = "2099-01-01T00:00:00Z",
        seed_profile_token: bool = False,
    ) -> dict[str, Any]:
        cred = self.write_agy_credential_file(
            label=label,
            alnum_id=alnum_id,
            access_token=access_token,
            refresh_token=refresh_token,
            email=email,
            expiry=expiry,
        )
        args = [
            "account",
            "register",
            "--label",
            label,
            "--provider",
            "agy",
            "--agent-types",
            "agy,antigravity",
            "--credential-ref",
            cred["credential_ref"],
            "--concurrency-cap",
            str(concurrency_cap),
        ]
        if tags:
            args.extend(["--tags", ",".join(tags)])
        result = self.cli_ok(*args)
        account_id = result["account_id"]
        pdir = self.profile_dir(account_id)
        gdir = self.profile_gemini_dir(account_id)
        if seed_profile_token:
            gdir.mkdir(parents=True, exist_ok=True)
            os.chmod(pdir, 0o700)
            tok_file = gdir / "antigravity-oauth-token"
            tok_file.write_text(
                json.dumps(
                    {
                        "token": {
                            "access_token": cred["access_token"],
                            "token_type": "Bearer",
                            "refresh_token": cred["refresh_token"],
                            "expiry": expiry,
                        },
                        "auth_method": "consumer",
                    }
                ),
                encoding="utf-8",
            )
            os.chmod(tok_file, 0o600)
        return {
            **cred,
            "account_id": account_id,
            "label": label,
            "profile_dir": pdir,
            "gemini_dir": gdir,
        }

    def register_non_agy_account(
        self,
        label: str,
        *,
        provider: str = "mock",
        agent_types: str = "mock",
        credential_ref: str = "ref:none",
        concurrency_cap: int = 2,
    ) -> dict[str, Any]:
        result = self.cli_ok(
            "account",
            "register",
            "--label",
            label,
            "--provider",
            provider,
            "--agent-types",
            agent_types,
            "--credential-ref",
            credential_ref,
            "--concurrency-cap",
            str(concurrency_cap),
        )
        return {
            "account_id": result["account_id"],
            "label": label,
            "provider": provider,
        }

    def get_session(self, session_id: str) -> dict[str, Any]:
        return self.cli_ok("session", "get", session_id)

    def wait_for_session_state(
        self,
        session_id: str,
        expected_states: Sequence[str],
        *,
        timeout: float = 10.0,
    ) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        last: dict[str, Any] = {}
        while time.monotonic() < deadline:
            last = self.get_session(session_id)
            if last.get("state") in expected_states:
                return last
            time.sleep(0.05)
        raise AssertionError(
            f"Session {session_id} did not reach {expected_states} within {timeout}s; last={last}"
        )

    def read_agy_logs(self) -> list[dict[str, Any]]:
        return read_agy_logs(self.agy_log_dir)

    def wait_for_agy_logs(self, expected_count: int, *, timeout: float = 10.0) -> list[dict[str, Any]]:
        return wait_for_agy_logs(self.agy_log_dir, expected_count, timeout=timeout)
