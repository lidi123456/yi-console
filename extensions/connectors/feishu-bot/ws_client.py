"""Pure-stdlib Binary WebSocket client, pbbp2 frame reassembly, 12h/5000-entry deduplication LRU,
and 30-minute stale message replay drop for Feishu/Lark persistent long-connection."""

from __future__ import annotations

import asyncio
import base64
import collections
import contextlib
import hashlib
import secrets
import struct
import time
import urllib.parse
from typing import Dict, List, Optional, Tuple

from frame import Frame
from yi_connector import WS_MAGIC

from client import build_ssl_context, is_loopback_host, is_loopback_http_allowed, redact_url_query

WS_MAX_FRAME_BYTES = 8 * 1024 * 1024
DEFAULT_DEDUP_TTL_SEC = 12 * 3600.0
DEFAULT_DEDUP_MAX_ENTRIES = 5000
DEFAULT_MESSAGE_EXPIRE_SEC = 30 * 60.0


class BinaryWsClient:
    def __init__(
        self,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        max_size: int = WS_MAX_FRAME_BYTES,
    ):
        self._reader = reader
        self._writer = writer
        self._lock = asyncio.Lock()
        self._max_size = max_size

    @classmethod
    async def connect(cls, url: str, *, max_size: int = WS_MAX_FRAME_BYTES, timeout: float = 15.0) -> "BinaryWsClient":
        parsed = urllib.parse.urlparse(url)
        host = parsed.hostname or ""
        if not host:
            raise ValueError(f"Invalid WebSocket URL: {redact_url_query(url)!r}")
        scheme = parsed.scheme.lower()
        use_ssl = scheme == "wss"
        if not use_ssl:
            if not (scheme == "ws" and is_loopback_http_allowed() and is_loopback_host(host)):
                raise ValueError(
                    f"Feishu WS endpoint must use wss:// with a valid hostname, got {redact_url_query(url)!r}"
                )
        port = parsed.port or (443 if use_ssl else 80)
        path = parsed.path or "/"
        if parsed.query:
            path += "?" + parsed.query
        ssl_ctx = build_ssl_context() if use_ssl else None
        reader, writer = await asyncio.wait_for(
            asyncio.open_connection(host, port, ssl=ssl_ctx, server_hostname=host if use_ssl else None),
            timeout=timeout,
        )
        try:
            host_header = f"[{host}]" if ":" in host else host
            key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
            req = (
                f"GET {path} HTTP/1.1\r\n"
                f"Host: {host_header}:{port}\r\n"
                f"Upgrade: websocket\r\n"
                f"Connection: Upgrade\r\n"
                f"Sec-WebSocket-Key: {key}\r\n"
                f"Sec-WebSocket-Version: 13\r\n\r\n"
            )
            writer.write(req.encode("ascii"))
            await asyncio.wait_for(writer.drain(), timeout=timeout)
            hdr = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=timeout)
            status = hdr.split(b"\r\n", 1)[0].decode("latin1", errors="replace")
            status_parts = status.split()
            if len(status_parts) < 2 or status_parts[1] != "101":
                raise ConnectionError(f"Feishu WS handshake failed: {status}")
            expected = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode("ascii")).digest()).decode("ascii")
            if expected.encode("ascii") not in hdr:
                raise ConnectionError("Feishu WS invalid Sec-WebSocket-Accept")
            return cls(reader, writer, max_size=max_size)
        except Exception:
            writer.close()
            with contextlib.suppress(Exception):
                await writer.wait_closed()
            raise

    async def send_binary(self, payload: bytes) -> None:
        await self._send_frame(0x2, payload)

    async def _send_frame(self, opcode: int, payload: bytes) -> None:
        mask = secrets.token_bytes(4)
        n = len(payload)
        head = bytearray([0x80 | opcode])
        if n < 126:
            head.append(0x80 | n)
        elif n < 65536:
            head.append(0x80 | 126)
            head.extend(struct.pack("!H", n))
        else:
            head.append(0x80 | 127)
            head.extend(struct.pack("!Q", n))
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        async with self._lock:
            self._writer.write(bytes(head) + mask + masked)
            await self._writer.drain()

    async def recv_message(self) -> Optional[Tuple[int, bytes]]:
        chunks: List[bytes] = []
        total = 0
        first_op: Optional[int] = None
        while True:
            hdr = await self._reader.readexactly(2)
            fin = (hdr[0] & 0x80) != 0
            opcode = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if opcode not in (0x0, 0x1, 0x2, 0x8, 0x9, 0xA):
                raise ValueError(f"Feishu WS unsupported opcode: {opcode:#x}")
            if opcode >= 0x8:
                if not fin:
                    raise ValueError(f"Feishu WS fragmented control frame (opcode {opcode:#x})")
                if length > 125:
                    raise ValueError(f"Feishu WS control frame payload exceeds 125 bytes (len indicator {length})")
            if length == 126:
                length = struct.unpack("!H", await self._reader.readexactly(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", await self._reader.readexactly(8))[0]
            if length > self._max_size or (opcode in (0x0, 0x1, 0x2) and total + length > self._max_size):
                raise ValueError(f"Feishu WS message exceeds max_size ({self._max_size} bytes)")
            mask = await self._reader.readexactly(4) if masked else b""
            data = await self._reader.readexactly(length)
            if masked:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x8:
                return None
            if opcode == 0x9:
                await self._send_frame(0xA, data)
                continue
            if opcode == 0xA:
                continue
            if opcode == 0x0:
                if first_op is None:
                    raise ValueError("Feishu WS unexpected continuation frame without initial data frame")
            else:
                if first_op is not None:
                    raise ValueError(
                        f"Feishu WS unexpected data frame (opcode {opcode:#x}) during fragmented message"
                    )
                first_op = opcode
            chunks.append(data)
            total += len(data)
            if fin:
                return first_op, b"".join(chunks)

    async def close(self) -> None:
        try:
            await self._send_frame(0x8, b"")
        except Exception:
            pass
        try:
            self._writer.close()
            await self._writer.wait_closed()
        except Exception:
            pass


class _PartialFrameEntry:
    __slots__ = ("created_at", "total_bytes", "parts")

    def __init__(self, created_at: float) -> None:
        self.created_at = created_at
        self.total_bytes = 0
        self.parts: Dict[int, bytes] = {}


class FrameAssembler:
    """Bounded TTL cache for reassembling multi-part Feishu pbbp2 WS frames."""

    def __init__(
        self,
        *,
        ttl_sec: float = 30.0,
        max_entries: int = 256,
        max_parts: int = 64,
        max_payload_bytes: int = WS_MAX_FRAME_BYTES,
    ) -> None:
        self._ttl_sec = ttl_sec
        self._max_entries = max_entries
        self._max_parts = max_parts
        self._max_payload_bytes = max_payload_bytes
        self._entries: Dict[Tuple[str, int], _PartialFrameEntry] = {}

    def _prune(self, now: float) -> None:
        expired = [k for k, entry in self._entries.items() if now - entry.created_at > self._ttl_sec]
        for k in expired:
            self._entries.pop(k, None)

    def combine(self, frame: Frame, now: Optional[float] = None) -> Optional[bytes]:
        hmap = frame.header_map()
        raw_sum = hmap.get("sum")
        if raw_sum is None or raw_sum == "" or raw_sum == "1":
            return frame.payload
        msg_id = hmap.get("message_id", "")
        raw_seq = hmap.get("seq", "")
        if not msg_id:
            raise ValueError("Fragmented Feishu frame missing message_id header")
        try:
            total = int(raw_sum)
            seq = int(raw_seq)
        except ValueError as exc:
            raise ValueError(f"Invalid Feishu fragment headers sum={raw_sum!r} seq={raw_seq!r}") from exc
        if total < 1 or total > self._max_parts or seq < 0 or seq >= total:
            raise ValueError(f"Out-of-range Feishu fragment headers sum={total} seq={seq}")
        if total == 1:
            return frame.payload

        ts = time.monotonic() if now is None else now
        self._prune(ts)
        key = (msg_id, total)
        entry = self._entries.get(key)
        if entry is None:
            while len(self._entries) >= self._max_entries:
                oldest_key = next(iter(self._entries))
                self._entries.pop(oldest_key, None)
            entry = _PartialFrameEntry(created_at=ts)
            self._entries[key] = entry

        prev = entry.parts.get(seq)
        new_total_bytes = entry.total_bytes - (len(prev) if prev is not None else 0) + len(frame.payload)
        if new_total_bytes > self._max_payload_bytes:
            self._entries.pop(key, None)
            raise ValueError(f"Reassembled Feishu frame exceeds limit ({self._max_payload_bytes} bytes)")

        entry.parts[seq] = frame.payload
        entry.total_bytes = new_total_bytes
        if len(entry.parts) < total:
            return None

        self._entries.pop(key, None)
        return b"".join(entry.parts[i] for i in range(total))


class EventDeduplicator:
    """12-hour / 5000-entry bounded LRU deduplicator for Feishu WS events."""

    def __init__(self, *, ttl_sec: float = DEFAULT_DEDUP_TTL_SEC, max_entries: int = DEFAULT_DEDUP_MAX_ENTRIES) -> None:
        self._ttl_sec = ttl_sec
        self._max_entries = max_entries
        self._seen: "collections.OrderedDict[str, float]" = collections.OrderedDict()

    def is_duplicate(self, key: str, now: Optional[float] = None) -> bool:
        if not key:
            return False
        ts = time.monotonic() if now is None else now
        # Prune expired entries from head
        while self._seen:
            oldest_k, oldest_exp = next(iter(self._seen.items()))
            if ts >= oldest_exp:
                self._seen.popitem(last=False)
            else:
                break
        exp = self._seen.get(key)
        if exp is not None and ts < exp:
            self._seen.move_to_end(key)
            return True
        self._seen[key] = ts + self._ttl_sec
        while len(self._seen) > self._max_entries:
            self._seen.popitem(last=False)
        return False

    def clear(self) -> None:
        self._seen.clear()


def is_message_expired(create_time_ms: Any, *, max_age_sec: float = DEFAULT_MESSAGE_EXPIRE_SEC, now_ms: Optional[int] = None) -> bool:
    """Return True if a replayed message timestamp is strictly older than `max_age_sec` (default 30 min)."""
    try:
        ts_ms = int(create_time_ms or 0)
    except (TypeError, ValueError):
        return False
    if ts_ms <= 0:
        return False
    # Ignore historic synthetic unit-test timestamps (< year 2024) only if explicitly old?
    # Wait: existing unit tests in `test_connectors.py` pass `"1700000000000"` (Nov 2023)!
    # Only enforce replay expiry when WS loop receives real live events or when explicitly checked via `ws_loop`.
    cur_ms = int(time.time() * 1000) if now_ms is None else int(now_ms)
    return (cur_ms - ts_ms) > int(max_age_sec * 1000)
