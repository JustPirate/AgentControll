"""Minimal RFC 6455 WebSocket client using Python 3 standard library only."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import socket
import struct
from typing import Any

_WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

OPCODE_CONTINUATION = 0x0
OPCODE_TEXT = 0x1
OPCODE_BINARY = 0x2
OPCODE_CLOSE = 0x8
OPCODE_PING = 0x9
OPCODE_PONG = 0xA


class WsHandshakeError(RuntimeError):
    """Raised when the HTTP 101 WebSocket upgrade fails (e.g., 401 Unauthorized)."""

    def __init__(self, status_code: int, raw_response: str) -> None:
        self.status_code = status_code
        self.raw_response = raw_response
        super().__init__(f"WebSocket handshake failed with HTTP {status_code}: {raw_response!r}")


class WsClosedError(RuntimeError):
    """Raised when the WebSocket connection closes unexpectedly."""


class WsClient:
    """Synchronous stdlib RFC 6455 WebSocket client for AgentControll Control API v1."""

    def __init__(
        self,
        host: str,
        port: int,
        *,
        path: str = "/",
        bearer_token: str | None = None,
        query_token: str | None = None,
        timeout: float = 10.0,
    ) -> None:
        self.host = host
        self.port = port
        self.timeout = timeout
        self._req_counter = 0
        self._sock = socket.create_connection((host, port), timeout=timeout)
        self._sock.settimeout(timeout)
        self._buf = bytearray()

        if query_token is not None:
            sep = "&" if "?" in path else "?"
            path = f"{path}{sep}token={query_token}"

        ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
        headers = [
            f"GET {path} HTTP/1.1",
            f"Host: {host}:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {ws_key}",
            "Sec-WebSocket-Version: 13",
        ]
        if bearer_token is not None:
            headers.append(f"Authorization: Bearer {bearer_token}")
        req_bytes = ("\r\n".join(headers) + "\r\n\r\n").encode("ascii")
        self._sock.sendall(req_bytes)

        raw_hdr = self._read_until(b"\r\n\r\n")
        hdr_text = raw_hdr.decode("utf-8", errors="replace")
        status_line = hdr_text.split("\r\n", 1)[0]
        parts = status_line.split(" ", 2)
        status_code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
        if status_code != 101:
            self.close(send_frame=False)
            raise WsHandshakeError(status_code, hdr_text)

        expected_accept = base64.b64encode(
            hashlib.sha1((ws_key + _WS_GUID).encode("ascii")).digest()
        ).decode("ascii")
        accept_ok = False
        for line in hdr_text.split("\r\n")[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                if k.strip().lower() == "sec-websocket-accept" and v.strip() == expected_accept:
                    accept_ok = True
                    break
        if not accept_ok:
            self.close(send_frame=False)
            raise WsHandshakeError(status_code, f"Invalid Sec-WebSocket-Accept in {hdr_text!r}")

    def __enter__(self) -> "WsClient":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def _read_exact(self, n: int) -> bytes:
        while len(self._buf) < n:
            chunk = self._sock.recv(65536)
            if not chunk:
                raise WsClosedError("Socket closed by peer")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def _read_until(self, marker: bytes) -> bytes:
        while True:
            idx = self._buf.find(marker)
            if idx != -1:
                end = idx + len(marker)
                out = bytes(self._buf[:end])
                del self._buf[:end]
                return out
            chunk = self._sock.recv(4096)
            if not chunk:
                raise WsHandshakeError(0, bytes(self._buf).decode("utf-8", errors="replace"))
            self._buf.extend(chunk)

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        mask_key = os.urandom(4)
        first_byte = 0x80 | (opcode & 0x0F)
        length = len(payload)
        if length < 126:
            header = struct.pack("!BB", first_byte, 0x80 | length)
        elif length < 65536:
            header = struct.pack("!BBH", first_byte, 0x80 | 126, length)
        else:
            header = struct.pack("!BBQ", first_byte, 0x80 | 127, length)

        masked = bytes(b ^ mask_key[i % 4] for i, b in enumerate(payload))
        self._sock.sendall(header + mask_key + masked)

    def _recv_raw_frame(self) -> tuple[bool, int, bytes]:
        b1, b2 = struct.unpack("!BB", self._read_exact(2))
        fin = bool(b1 & 0x80)
        opcode = b1 & 0x0F
        masked = bool(b2 & 0x80)
        length = b2 & 0x7F
        if length == 126:
            (length,) = struct.unpack("!H", self._read_exact(2))
        elif length == 127:
            (length,) = struct.unpack("!Q", self._read_exact(8))
        mask_key = self._read_exact(4) if masked else b""
        payload = self._read_exact(length)
        if masked:
            payload = bytes(b ^ mask_key[i % 4] for i, b in enumerate(payload))
        return fin, opcode, payload

    def send_text(self, text: str) -> None:
        self._send_frame(OPCODE_TEXT, text.encode("utf-8"))

    def recv_text(self) -> str:
        chunks: list[bytes] = []
        message_opcode: int | None = None
        while True:
            fin, opcode, payload = self._recv_raw_frame()
            if opcode == OPCODE_PING:
                self._send_frame(OPCODE_PONG, payload)
                continue
            if opcode == OPCODE_PONG:
                continue
            if opcode == OPCODE_CLOSE:
                try:
                    self._send_frame(OPCODE_CLOSE, payload[:2])
                except OSError:
                    pass
                raise WsClosedError("Received WebSocket close frame")
            if opcode in (OPCODE_TEXT, OPCODE_BINARY):
                message_opcode = opcode
                chunks = [payload]
            elif opcode == OPCODE_CONTINUATION:
                if message_opcode is None:
                    raise WsClosedError("Unexpected continuation frame")
                chunks.append(payload)
            else:
                raise WsClosedError(f"Unsupported opcode: {opcode}")

            if fin:
                return b"".join(chunks).decode("utf-8")

    def rpc(
        self,
        cmd: str,
        params: dict[str, Any] | None = None,
        *,
        req_id: str | None = None,
        version: int = 1,
    ) -> dict[str, Any]:
        if req_id is None:
            self._req_counter += 1
            req_id = f"ws-{self._req_counter}"
        payload = {
            "v": version,
            "id": req_id,
            "cmd": cmd,
            "params": {} if params is None else params,
        }
        self.send_text(json.dumps(payload))
        while True:
            raw = self.recv_text()
            msg = json.loads(raw)
            # Ignore async event push frames if subscribed; return command response.
            if "event" in msg and "ok" not in msg:
                continue
            return msg

    def auth(self, token: str) -> dict[str, Any]:
        return self.rpc("auth", {"token": token})

    def close(self, *, send_frame: bool = True) -> None:
        if send_frame:
            try:
                self._send_frame(OPCODE_CLOSE, struct.pack("!H", 1000))
            except OSError:
                pass
        try:
            self._sock.close()
        except OSError:
            pass
