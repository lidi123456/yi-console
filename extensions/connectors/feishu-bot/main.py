#!/usr/bin/env python3
"""Official Feishu / Lark Open Platform Bot Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- Connects to Feishu/Lark via official persistent WebSocket long-connection (no public IP needed)
- Parses text, rich-text (post), card, image, and file messages with accurate @mention detection
- Resolves sender display names (cached in YCP kv)
- Renders Feishu Interactive Cards for `action="confirm"`, handles card button clicks via
  `interactions/resolve`, and updates cards in-place via `action="update"`
- Implements `context/read`, `media/fetch`, and 4 Feishu tools for Bots
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import json
import os
import re
import secrets
import ssl
import struct
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Awaitable, Dict, List, Optional, Set, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from frame import Frame  # noqa: E402
from yi_connector import WS_MAGIC, YcpConnector  # noqa: E402

PROMPT_HINT = """Feishu / Lark Open Platform Bot connector.
- Inbound `dm` / `group` messages have `isThreadScoped: false` unless inside a Feishu topic thread (`omt_...`); quoted replies pass `replyToId`.
- Supports rich Interactive Cards for `ask_confirm` and `confirm` policy gates; clicking a button in Feishu syncs directly with Yi Console.
- Exposes a standard MCP server `feishu` (discover tools progressively via `yi_mcp` `mcp_guide("feishu")`).
"""

conn = YcpConnector(
    name="feishu-bot",
    version="1.0.0",
    capabilities=[
        "inbox",
        "outbox",
        "outbox.interactive",
        "outbox.update",
        "interactions",
        "mcp",
        "resources.context",
        "resources.media",
    ],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="feishu",
    mcp_description="Feishu/Lark Open Platform MCP server (list chats, get user profile, read docs, send message)",
)

FEISHU_ID_RE = re.compile(r"\A[A-Za-z0-9_-]{1,128}\Z")
AUTH_EXPIRED_CODES = frozenset({99991661, 99991663, 99991664})
# 5.5 MiB raw (~7.33 MiB Base64), staying safely under the 8 MiB YCP WS message limit.
MAX_INLINE_MEDIA_BYTES = 11 * 512 * 1024
DEFAULT_MAX_MEDIA_BYTES = MAX_INLINE_MEDIA_BYTES
MAX_ALLOWED_MEDIA_BYTES = MAX_INLINE_MEDIA_BYTES
WS_MAX_FRAME_BYTES = 8 * 1024 * 1024
ASYNC_EVENT_ACK_BUDGET_SEC = 2.0
NEGATIVE_NAME_CACHE_TTL_SEC = 600.0
NEGATIVE_NAME_CACHE_MAX_ENTRIES = 500
_URL_QUERY_RE = re.compile(r"((?:wss?|https?)://[^\s'\"<>?#]+)\?[^\s'\"<>#]+", re.IGNORECASE)


def redact_url_query(url: str) -> str:
    """Strip query parameters (such as access_key or ticket) from a URL before logging."""
    parsed = urllib.parse.urlsplit(url)
    if not parsed.query:
        return url
    return urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, parsed.path, "<redacted>", parsed.fragment))


def redact_urls_in_text(text: str) -> str:
    """Redact query strings in any http(s)/ws(s) URLs appearing inside error or log text."""
    return _URL_QUERY_RE.sub(r"\1?<redacted>", text)


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disallow all 3xx HTTP redirects so Bearer tokens and secrets are never leaked."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    def http_error_302(self, req: Any, fp: Any, code: int, msg: str, headers: Any) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def _build_ssl_context() -> ssl.SSLContext:
    """Create a verified TLS context that also works with python.org macOS installers whose OpenSSL CA store is empty."""
    ctx = ssl.create_default_context()
    try:
        if ctx.cert_store_stats().get("x509_ca", 0) == 0:
            ca_file = None
            try:
                import certifi  # type: ignore

                ca_file = certifi.where()
            except Exception:
                if os.path.isfile("/etc/ssl/cert.pem"):
                    ca_file = "/etc/ssl/cert.pem"
            if ca_file:
                ctx.load_verify_locations(cafile=ca_file)
    except Exception:
        pass
    return ctx


_SSL_CONTEXT = _build_ssl_context()
_NO_REDIRECT_OPENER = urllib.request.build_opener(
    NoRedirectHandler,
    urllib.request.HTTPSHandler(context=_SSL_CONTEXT),
)


def validate_feishu_id(value: Any, field_name: str = "id") -> str:
    """Strictly validate Feishu identifiers before interpolating into URLs."""
    if not isinstance(value, str) or not FEISHU_ID_RE.fullmatch(value):
        raise ValueError(f"Invalid Feishu {field_name}: {value!r}")
    return value


def validate_feishu_domain(domain: str) -> str:
    """Ensure configured Feishu API domain uses https:// with a valid hostname and no path/query/fragment."""
    raw = domain.strip()
    parsed = urllib.parse.urlparse(raw)
    if parsed.scheme.lower() != "https" or not parsed.hostname:
        raise ValueError(f"Feishu domain must use https:// with a non-empty hostname, got {domain!r}")
    if parsed.username or parsed.password or parsed.params or parsed.query or parsed.fragment:
        raise ValueError(f"Feishu domain must not include credentials, params, query, or fragment: {domain!r}")
    if parsed.path not in ("", "/"):
        raise ValueError(f"Feishu domain must not include a path: {domain!r}")
    # Trigger port validation if a port was explicitly specified.
    _ = parsed.port
    return raw.rstrip("/")

# Optional: users can also attach external standard MCP servers (such as @larksuiteoapi/lark-mcp) via config.extraMcpServers
for _extra in (conn.config.get("extraMcpServers") or []):
    if isinstance(_extra, dict) and _extra.get("name"):
        conn.expose_mcp_server(_extra)


def cfg_str(key: str, env_key: str, default: str = "") -> str:
    val = conn.config.get(key)
    if isinstance(val, str) and val.strip():
        return val.strip()
    return os.environ.get(env_key, default).strip()


# ---------- Pure-stdlib Async Binary TLS WebSocket Client (for Feishu Long-Connection) ----------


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
        use_ssl = parsed.scheme == "wss"
        port = parsed.port or (443 if use_ssl else 80)
        path = parsed.path or "/"
        if parsed.query:
            path += "?" + parsed.query
        ssl_ctx = _build_ssl_context() if use_ssl else None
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
            if "101" not in status:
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
        first_op = 0x2
        while True:
            hdr = await self._reader.readexactly(2)
            fin = (hdr[0] & 0x80) != 0
            opcode = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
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
            if opcode in (0x1, 0x2):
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


# ---------- Feishu Open API HTTP Client ----------


class FeishuHttpError(RuntimeError):
    def __init__(self, status_code: int, body: str) -> None:
        self.status_code = status_code
        self.body = body
        super().__init__(f"Feishu HTTP {status_code}: {body[:300]}")


class FeishuClient:
    def __init__(self) -> None:
        self._token: str = ""
        self._token_exp: float = 0.0
        self._token_lock: Optional[asyncio.Lock] = None
        self._token_lock_loop: Optional[asyncio.AbstractEventLoop] = None
        self.bot_open_id: str = ""
        self._name_cache: Dict[str, str] = {}
        self._name_neg_cache: Dict[str, float] = {}

    def _get_token_lock(self) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._token_lock is None or self._token_lock_loop is not loop:
            self._token_lock = asyncio.Lock()
            self._token_lock_loop = loop
        return self._token_lock

    def invalidate_token(self, stale_token: Optional[str] = None) -> None:
        if stale_token is None or self._token == stale_token:
            self._token = ""
            self._token_exp = 0.0

    @property
    def app_id(self) -> str:
        return cfg_str("appId", "FEISHU_APP_ID")

    @property
    def app_secret(self) -> str:
        return cfg_str("appSecret", "FEISHU_APP_SECRET")

    @property
    def domain(self) -> str:
        return validate_feishu_domain(cfg_str("domain", "FEISHU_DOMAIN", "https://open.feishu.cn"))

    def _http_sync(
        self,
        method: str,
        url: str,
        body: Optional[Dict[str, Any]] = None,
        headers: Optional[Dict[str, str]] = None,
        raw_bytes: bool = False,
        max_bytes: Optional[int] = None,
    ) -> Any:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
        req_headers = {"Content-Type": "application/json; charset=utf-8"}
        if headers:
            req_headers.update(headers)
        req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
        effective_limit = max_bytes if max_bytes is not None else (16 * 1024 * 1024)
        try:
            with _NO_REDIRECT_OPENER.open(req, timeout=20) as resp:
                cl_hdr = resp.headers.get("Content-Length")
                if cl_hdr is not None:
                    try:
                        cl_val = int(cl_hdr.strip())
                    except ValueError:
                        cl_val = -1
                    if cl_val > effective_limit:
                        raise ValueError(f"Response Content-Length ({cl_val}) exceeds maxBytes ({effective_limit})")
                chunks: List[bytes] = []
                total = 0
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > effective_limit:
                        raise ValueError(f"Response exceeds maxBytes limit ({effective_limit} bytes)")
                    chunks.append(chunk)
                raw = b"".join(chunks)
                if raw_bytes:
                    return raw, resp.headers.get("Content-Type", "application/octet-stream")
                return json.loads(raw.decode("utf-8"))
        except urllib.error.HTTPError as e:
            err_body = e.read(4096).decode("utf-8", errors="replace") if e.fp is not None else ""
            if not err_body.strip():
                err_body = str(e.reason or "")
            raise FeishuHttpError(e.code, err_body) from e

    async def tenant_token(self) -> str:
        now = time.time()
        if self._token and now < self._token_exp - 300:
            return self._token
        async with self._get_token_lock():
            now = time.time()
            if self._token and now < self._token_exp - 300:
                return self._token
            if not self.app_id or not self.app_secret:
                raise RuntimeError("Missing Feishu appId / appSecret in connector config")
            domain = self.domain
            res = await asyncio.to_thread(
                self._http_sync,
                "POST",
                f"{domain}/open-apis/auth/v3/tenant_access_token/internal",
                {"app_id": self.app_id, "app_secret": self.app_secret},
            )
            if res.get("code") != 0:
                raise RuntimeError(f"Feishu auth failed: {res.get('msg')}")
            self._token = str(res["tenant_access_token"])
            self._token_exp = now + float(res.get("expire", 7200))
            return self._token

    @staticmethod
    def _is_auth_expired_http(exc: FeishuHttpError) -> bool:
        if exc.status_code == 401:
            return True
        try:
            body_obj = json.loads(exc.body)
            if isinstance(body_obj, dict) and body_obj.get("code") in AUTH_EXPIRED_CODES:
                return True
        except Exception:
            pass
        return False

    async def api(self, method: str, path: str, body: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        domain = self.domain
        for attempt in range(2):
            tok = await self.tenant_token()
            try:
                res = await asyncio.to_thread(
                    self._http_sync,
                    method,
                    f"{domain}{path}",
                    body,
                    {"Authorization": f"Bearer {tok}"},
                )
            except FeishuHttpError as exc:
                if attempt == 0 and self._is_auth_expired_http(exc):
                    self.invalidate_token(tok)
                    continue
                raise
            if isinstance(res, dict) and res.get("code", 0) != 0:
                if attempt == 0 and res.get("code") in AUTH_EXPIRED_CODES:
                    self.invalidate_token(tok)
                    continue
                raise RuntimeError(f"Feishu API {path} error {res.get('code')}: {res.get('msg')}")
            return res
        raise RuntimeError(f"Feishu API {path} failed after token refresh retry")

    async def fetch_ws_endpoint(self) -> Dict[str, Any]:
        domain = self.domain
        res = await asyncio.to_thread(
            self._http_sync,
            "POST",
            f"{domain}/callback/ws/endpoint",
            {"AppID": self.app_id, "AppSecret": self.app_secret},
            {"locale": "zh"},
        )
        if res.get("code") != 0:
            raise RuntimeError(f"Feishu WS endpoint failed: {res.get('msg')}")
        return res.get("data") or {}

    async def load_bot_info(self) -> None:
        try:
            res = await self.api("GET", "/open-apis/bot/v3/info")
            self.bot_open_id = str((res.get("bot") or {}).get("open_id") or "")
        except Exception as exc:
            sys.stderr.write(f"[feishu-bot] failed to load bot info: {exc}\n")

    def _cache_negative_name(self, open_id: str, now: float) -> None:
        self._name_neg_cache.pop(open_id, None)
        if len(self._name_neg_cache) >= NEGATIVE_NAME_CACHE_MAX_ENTRIES:
            expired = [k for k, exp in self._name_neg_cache.items() if now >= exp]
            for k in expired:
                self._name_neg_cache.pop(k, None)
        while len(self._name_neg_cache) >= NEGATIVE_NAME_CACHE_MAX_ENTRIES:
            oldest = next(iter(self._name_neg_cache))
            self._name_neg_cache.pop(oldest, None)
        self._name_neg_cache[open_id] = now + NEGATIVE_NAME_CACHE_TTL_SEC

    async def resolve_user_name(self, open_id: str) -> str:
        if not open_id:
            return ""
        try:
            safe_id = validate_feishu_id(open_id, "openId")
        except ValueError:
            return open_id
        if safe_id in self._name_cache:
            return self._name_cache[safe_id]
        now = time.monotonic()
        neg_exp = self._name_neg_cache.get(safe_id)
        if neg_exp is not None:
            if now < neg_exp:
                return safe_id
            self._name_neg_cache.pop(safe_id, None)
        try:
            cached = await conn.kv_get(f"user:{safe_id}")
            if cached:
                self._name_cache[safe_id] = cached
                self._name_neg_cache.pop(safe_id, None)
                return cached
        except Exception:
            pass
        try:
            res = await self.api(
                "GET",
                f"/open-apis/contact/v3/users/{urllib.parse.quote(safe_id, safe='')}?user_id_type=open_id",
            )
            user = (res.get("data") or {}).get("user") or {}
            name = str(user.get("name") or user.get("en_name") or "")
            if name:
                self._name_cache[safe_id] = name
                self._name_neg_cache.pop(safe_id, None)
                try:
                    await conn.kv_set(f"user:{safe_id}", name)
                except Exception:
                    pass
                return name
        except Exception:
            pass
        self._cache_negative_name(safe_id, time.monotonic())
        return safe_id

    async def send_message(self, receive_id_type: str, receive_id: str, msg_type: str, content: Any) -> str:
        safe_type = validate_feishu_id(receive_id_type, "receiveIdType")
        safe_id = validate_feishu_id(receive_id, "receiveId")
        content_str = content if isinstance(content, str) else json.dumps(content, ensure_ascii=False)
        res = await self.api(
            "POST",
            f"/open-apis/im/v1/messages?receive_id_type={urllib.parse.quote(safe_type, safe='')}",
            {"receive_id": safe_id, "msg_type": msg_type, "content": content_str},
        )
        return str((res.get("data") or {}).get("message_id") or "")

    async def reply_message(self, message_id: str, msg_type: str, content: Any) -> str:
        safe_mid = validate_feishu_id(message_id, "messageId")
        content_str = content if isinstance(content, str) else json.dumps(content, ensure_ascii=False)
        res = await self.api(
            "POST",
            f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}/reply",
            {"msg_type": msg_type, "content": content_str},
        )
        return str((res.get("data") or {}).get("message_id") or "")

    async def update_card(self, message_id: str, card: Dict[str, Any]) -> None:
        safe_mid = validate_feishu_id(message_id, "messageId")
        await self.api(
            "PATCH",
            f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}",
            {"content": json.dumps(card, ensure_ascii=False)},
        )

    async def download_resource(
        self,
        message_id: str,
        file_key: str,
        res_type: str,
        *,
        max_bytes: int = DEFAULT_MAX_MEDIA_BYTES,
    ) -> Tuple[bytes, str]:
        safe_mid = validate_feishu_id(message_id, "messageId")
        safe_key = validate_feishu_id(file_key, "fileKey")
        safe_type = validate_feishu_id(res_type, "resourceType")
        domain = self.domain
        url = (
            f"{domain}/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}"
            f"/resources/{urllib.parse.quote(safe_key, safe='')}?type={urllib.parse.quote(safe_type, safe='')}"
        )
        for attempt in range(2):
            tok = await self.tenant_token()
            try:
                return await asyncio.to_thread(
                    self._http_sync,
                    "GET",
                    url,
                    None,
                    {"Authorization": f"Bearer {tok}"},
                    True,
                    max_bytes,
                )
            except FeishuHttpError as exc:
                if attempt == 0 and self._is_auth_expired_http(exc):
                    self.invalidate_token(tok)
                    continue
                raise
        raise RuntimeError("Feishu resource download failed after token refresh retry")


feishu = FeishuClient()


# ---------- Feishu Message & Interactive Card Builders ----------


def parse_feishu_message(msg_type: str, raw_content: str, message_id: str) -> Tuple[str, List[Dict[str, Any]]]:
    attachments: List[Dict[str, Any]] = []
    if not isinstance(raw_content, str):
        raw_content = str(raw_content or "")
    try:
        data = json.loads(raw_content) if raw_content else {}
    except Exception:
        return raw_content, attachments
    if not isinstance(data, dict):
        return raw_content, attachments

    if msg_type == "text":
        return str(data.get("text") or ""), attachments

    if msg_type == "post":
        lines: List[str] = []
        body: Any = data.get("zh_cn")
        if not isinstance(body, dict):
            body = data.get("en_us")
        if not isinstance(body, dict):
            body = data
        if isinstance(body, dict):
            if body.get("title"):
                lines.append(str(body["title"]))
            content_rows = body.get("content")
            if isinstance(content_rows, list):
                for para in content_rows:
                    if not isinstance(para, list):
                        continue
                    row: List[str] = []
                    for seg in para:
                        if not isinstance(seg, dict):
                            continue
                        tag = seg.get("tag")
                        if tag == "text":
                            row.append(str(seg.get("text") or ""))
                        elif tag == "a":
                            row.append(f"{seg.get('text', '')} ({seg.get('href', '')})")
                        elif tag == "at":
                            row.append(f"@{seg.get('user_name') or seg.get('user_id', '')}")
                        elif tag == "img" and seg.get("image_key"):
                            ik = str(seg["image_key"])
                            attachments.append({
                                "id": ik,
                                "kind": "image",
                                "fetchRef": f"{message_id}|{ik}|image",
                            })
                            row.append("[image]")
                    if row:
                        lines.append("".join(row))
        return "\n".join(lines), attachments

    if msg_type == "image":
        ik = str(data.get("image_key") or "")
        if ik:
            attachments.append({"id": ik, "kind": "image", "fetchRef": f"{message_id}|{ik}|image"})
        return "[Image]", attachments

    if msg_type in ("file", "audio", "media"):
        fk = str(data.get("file_key") or "")
        fname = str(data.get("file_name") or fk)
        # Map Feishu "media" (video) messages to canonical YCP v1.0 "video" kind.
        kind = "video" if msg_type == "media" else msg_type
        if fk:
            attachments.append({
                "id": fk,
                "kind": kind,
                "name": fname,
                "fetchRef": f"{message_id}|{fk}|file",
            })
        return f"[{kind}: {fname}]", attachments

    if msg_type == "interactive":
        title = ""
        hdr = data.get("header")
        if isinstance(hdr, dict) and isinstance(hdr.get("title"), dict):
            title = str(hdr["title"].get("content") or "")
        return title or json.dumps(data, ensure_ascii=False)[:600], attachments

    return json.dumps(data, ensure_ascii=False)[:600], attachments


def build_confirm_card(bot_name: str, bot_id: str, inter: Dict[str, Any]) -> Dict[str, Any]:
    inter_id = str(inter.get("interactionId") or "")
    title = str(inter.get("title") or "Confirmation needed")
    summary = str(inter.get("summary") or "")
    details = str(inter.get("details") or "")
    options = inter.get("options") or []

    elements: List[Dict[str, Any]] = [
        {"tag": "div", "text": {"tag": "lark_md", "content": summary}},
    ]
    if details and details.strip() != summary.strip():
        elements.append({"tag": "div", "text": {"tag": "lark_md", "content": f"```\n{details[:1200]}\n```"}})

    actions: List[Dict[str, Any]] = []
    for opt in options[:4]:
        oid = str(opt.get("id") or "allow_once")
        label = str(opt.get("label") or oid)
        style = str(opt.get("style") or "default")
        btn_type = "primary" if style == "primary" else ("danger" if style == "danger" else "default")
        decision = oid if oid in ("allow_once", "allow_always", "reject") else "option"
        actions.append({
            "tag": "button",
            "text": {"tag": "plain_text", "content": label},
            "type": btn_type,
            "value": {
                "interactionId": inter_id,
                "botId": bot_id,
                "decision": decision,
                "optionId": oid,
            },
        })
    if actions:
        elements.append({"tag": "action", "actions": actions})
    elements.append({
        "tag": "note",
        "elements": [{"tag": "plain_text", "content": f"Bot: {bot_name} · ID: {inter_id}"}],
    })

    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": "blue",
            "title": {"tag": "plain_text", "content": f"{bot_name} · {title}"[:100]},
        },
        "elements": elements,
    }


def build_resolved_card(text: str, state: str) -> Dict[str, Any]:
    template = "green" if state == "resolved" else ("red" if state == "rejected" else "grey")
    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": template,
            "title": {"tag": "plain_text", "content": text[:100]},
        },
        "elements": [
            {"tag": "div", "text": {"tag": "lark_md", "content": f"**Status**: {text}"}},
        ],
    }


# ---------- YCP Outbox, Context, Media & Tools Handlers ----------


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> Optional[str]:
    action = str(env.get("action") or "send")
    target = env.get("target") or {}
    payload = env.get("payload") or {}
    bot_ref = env.get("bot") or {}
    bmeta = env.get("bindingMeta") or {}

    if action == "update":
        ext_mid = str(target.get("externalMessageId") or "")
        if not ext_mid:
            return None
        meta = payload.get("meta") or {}
        card = build_resolved_card(str(payload.get("text") or "Completed"), str(meta.get("state") or "resolved"))
        await feishu.update_card(ext_mid, card)
        return ext_mid

    if action == "confirm" and payload.get("interaction"):
        card = build_confirm_card(
            str(bot_ref.get("name") or "Yi Bot"),
            str(bot_ref.get("id") or ""),
            payload["interaction"],
        )
        owner_open = str(bmeta.get("ownerOpenId") or cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID"))
        chat_id = str(target.get("channelId") or bmeta.get("chatId") or cfg_str("defaultChatId", "FEISHU_DEFAULT_CHAT_ID"))
        if owner_open:
            return await feishu.send_message("open_id", owner_open, "interactive", card)
        if chat_id:
            return await feishu.send_message("chat_id", chat_id, "interactive", card)
        raise RuntimeError("Configure `ownerOpenId` or `defaultChatId` to deliver Feishu confirmation cards")

    text = str(payload.get("text") or "")
    msg_type = "text"
    content: Any = {"text": text}
    if payload.get("format") == "markdown":
        msg_type = "interactive"
        content = {
            "config": {"wide_screen_mode": True},
            "elements": [{"tag": "div", "text": {"tag": "lark_md", "content": text}}],
        }

    reply_to = str(target.get("replyToId") or "").strip()
    thread_id = str(target.get("threadId") or "").strip()
    if (action == "reply" and reply_to) or reply_to.startswith("om_"):
        return await feishu.reply_message(reply_to, msg_type, content)
    if thread_id.startswith("om_"):
        return await feishu.reply_message(thread_id, msg_type, content)

    chat_id = str(
        target.get("channelId")
        or (thread_id if not thread_id.startswith("omt_") else "")
        or bmeta.get("chatId")
        or cfg_str("defaultChatId", "FEISHU_DEFAULT_CHAT_ID")
    ).strip()
    if chat_id.startswith("om_"):
        return await feishu.reply_message(chat_id, msg_type, content)
    if chat_id.startswith("ou_"):
        return await feishu.send_message("open_id", chat_id, msg_type, content)
    if chat_id:
        return await feishu.send_message("chat_id", chat_id, msg_type, content)
    owner_open = str(bmeta.get("ownerOpenId") or cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID"))
    if owner_open:
        return await feishu.send_message("open_id", owner_open, msg_type, content)
    raise RuntimeError("No target chatId or ownerOpenId available for Feishu outbound message")


@conn.on_context
async def handle_context(params: Dict[str, Any]) -> Dict[str, Any]:
    thread_id = str(params.get("threadId") or "").strip()
    channel_id = str(params.get("channelId") or "").strip()
    if thread_id.startswith("omt_"):
        container_id = thread_id
        container_id_type = "thread"
    else:
        container_id = channel_id or thread_id
        if container_id.startswith("omt_"):
            container_id_type = "thread"
        elif container_id.startswith("om_"):
            raise ValueError(
                f"Invalid Feishu context target {container_id!r}: message IDs (om_...) cannot be read as a container; provide a chatId (oc_...) or topic threadId (omt_...)"
            )
        else:
            container_id_type = "chat"
    limit = min(50, max(1, int(params.get("limit") or 20)))
    cursor = params.get("cursor")
    if not container_id:
        return {"messages": []}
    safe_container_id = validate_feishu_id(container_id, "threadId" if container_id_type == "thread" else "chatId")
    qs = (
        f"container_id_type={container_id_type}"
        f"&container_id={urllib.parse.quote(safe_container_id, safe='')}"
        f"&page_size={limit}&sort_type=ByCreateTimeDesc"
    )
    if cursor:
        qs += f"&page_token={urllib.parse.quote(str(cursor), safe='')}"
    res = await feishu.api("GET", f"/open-apis/im/v1/messages?{qs}")
    raw_data = res.get("data") if isinstance(res, dict) else None
    data = raw_data if isinstance(raw_data, dict) else {}
    raw_items = data.get("items")
    items = raw_items if isinstance(raw_items, list) else []
    out = []
    for item in reversed(items):
        if not isinstance(item, dict):
            continue
        mid = str(item.get("message_id") or "")
        mtype = str(item.get("msg_type") or "text")
        raw_body = item.get("body")
        body_obj = raw_body if isinstance(raw_body, dict) else {}
        raw = str(body_obj.get("content") or "")
        text, _ = parse_feishu_message(mtype, raw, mid)
        raw_sender = item.get("sender")
        sender = raw_sender if isinstance(raw_sender, dict) else {}
        sid = str(sender.get("id") or "")
        try:
            occurred_at = int(item.get("create_time") or 0)
        except (TypeError, ValueError):
            occurred_at = 0
        out.append({
            "id": mid,
            "sender": {"id": sid, "role": "bot" if sender.get("sender_type") == "app" else "user"},
            "text": text,
            "occurredAt": occurred_at,
        })
    return {"messages": out, "nextCursor": data.get("page_token")}


@conn.on_media
async def handle_media(params: Dict[str, Any]) -> Dict[str, Any]:
    ref = str(params.get("fetchRef") or "")
    parts = ref.split("|")
    if len(parts) != 3:
        raise ValueError("Invalid Feishu fetchRef format (expected messageId|fileKey|type)")
    raw_max = params.get("maxBytes")
    if raw_max is None:
        max_bytes = MAX_INLINE_MEDIA_BYTES
    else:
        max_bytes = int(raw_max)
        if max_bytes < 1:
            raise ValueError("maxBytes must be a positive integer")
        max_bytes = min(max_bytes, MAX_INLINE_MEDIA_BYTES)
    raw, mime = await feishu.download_resource(parts[0], parts[1], parts[2], max_bytes=max_bytes)
    if len(raw) > MAX_INLINE_MEDIA_BYTES:
        raise ValueError(
            f"Media payload ({len(raw)} bytes) exceeds inline Base64 limit ({MAX_INLINE_MEDIA_BYTES} bytes)"
        )
    return {"mimeType": mime, "dataBase64": base64.b64encode(raw).decode("ascii"), "sizeBytes": len(raw)}


@conn.mcp_tool(
    name="feishu_list_chats",
    description="List Feishu group chats that the bot has joined.",
    read_only=True,
    input_schema={"type": "object", "properties": {"pageSize": {"type": "integer"}}},
)
async def tool_list_chats(inp: Dict[str, Any]) -> Dict[str, Any]:
    ps = min(50, max(1, int(inp.get("pageSize") or 20)))
    res = await feishu.api("GET", f"/open-apis/im/v1/chats?page_size={ps}")
    items = [
        {"chatId": c.get("chat_id"), "name": c.get("name"), "description": c.get("description")}
        for c in ((res.get("data") or {}).get("items") or [])
    ]
    return {"chats": items}


@conn.mcp_tool(
    name="feishu_get_user",
    description="Look up a Feishu user's display name and basic profile by open_id.",
    read_only=True,
    input_schema={"type": "object", "properties": {"openId": {"type": "string"}}, "required": ["openId"]},
)
async def tool_get_user(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_oid = inp.get("openId")
    oid = validate_feishu_id(raw_oid, "openId")
    res = await feishu.api("GET", f"/open-apis/contact/v3/users/{urllib.parse.quote(oid, safe='')}?user_id_type=open_id")
    u = (res.get("data") or {}).get("user") or {}
    return {"openId": oid, "name": u.get("name"), "enName": u.get("en_name"), "email": u.get("email")}


@conn.mcp_tool(
    name="feishu_read_doc",
    description="Read plain text content of a Feishu Docx document by document_id.",
    read_only=True,
    input_schema={"type": "object", "properties": {"documentId": {"type": "string"}}, "required": ["documentId"]},
)
async def tool_read_doc(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_doc_id = inp.get("documentId")
    doc_id = validate_feishu_id(raw_doc_id, "documentId")
    res = await feishu.api("GET", f"/open-apis/docx/v1/documents/{urllib.parse.quote(doc_id, safe='')}/raw_content")
    content = str((res.get("data") or {}).get("content") or "")
    return {"documentId": doc_id, "content": content[:20000]}


@conn.mcp_tool(
    name="feishu_send_message",
    description="Send a text message to a Feishu chat_id or open_id.",
    read_only=False,
    input_schema={
        "type": "object",
        "properties": {
            "receiveId": {"type": "string"},
            "receiveIdType": {"type": "string", "enum": ["chat_id", "open_id"]},
            "text": {"type": "string"},
        },
        "required": ["receiveId", "text"],
    },
)
async def tool_send_message(inp: Dict[str, Any]) -> Dict[str, Any]:
    rid = validate_feishu_id(inp.get("receiveId"), "receiveId")
    raw_rtype = inp.get("receiveIdType")
    rtype = validate_feishu_id(
        raw_rtype if raw_rtype is not None else ("open_id" if rid.startswith("ou_") else "chat_id"),
        "receiveIdType",
    )
    text = str(inp.get("text") or "")
    mid = await feishu.send_message(rtype, rid, "text", {"text": text})
    return {"sent": True, "messageId": mid}


# ---------- Feishu Long-Connection Frame Reassembly & Event Loop ----------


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


def _configured_owner_open_id(bot_id: str) -> str:
    owner_open = cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID")
    if owner_open:
        return owner_open
    for b in conn.bindings:
        if str(b.get("botId") or "") == bot_id:
            meta = b.get("meta")
            if isinstance(meta, dict) and isinstance(meta.get("ownerOpenId"), str) and meta["ownerOpenId"].strip():
                return meta["ownerOpenId"].strip()
    return ""


async def handle_feishu_event(payload_json: Dict[str, Any]) -> Dict[str, Any]:
    if not isinstance(payload_json, dict):
        return {}
    raw_header = payload_json.get("header")
    header = raw_header if isinstance(raw_header, dict) else {}
    ev_type = str(header.get("event_type") or "")
    raw_event = payload_json.get("event")
    event = raw_event if isinstance(raw_event, dict) else {}

    if ev_type == "card.action.trigger":
        raw_action = event.get("action")
        action = raw_action if isinstance(raw_action, dict) else {}
        raw_val = action.get("value")
        if isinstance(raw_val, str):
            try:
                raw_val = json.loads(raw_val)
            except Exception:
                raw_val = {}
        action_val = raw_val if isinstance(raw_val, dict) else {}
        raw_operator = event.get("operator")
        operator = raw_operator if isinstance(raw_operator, dict) else {}
        actor_id = str(operator.get("open_id") or "")
        inter_id = str(action_val.get("interactionId") or "")
        bot_id = str(action_val.get("botId") or "")
        decision = str(action_val.get("decision") or "allow_once")
        option_id = action_val.get("optionId")
        if inter_id and bot_id and actor_id:
            owner_open = _configured_owner_open_id(bot_id)
            actor_role = "owner" if (owner_open and actor_id == owner_open) else "user"
            actor_name = await feishu.resolve_user_name(actor_id)
            res = await conn.resolve_interaction(
                interaction_id=inter_id,
                bot_id=bot_id,
                decision=decision,
                option_id=str(option_id) if option_id else None,
                actor_id=actor_id,
                actor_name=actor_name,
                actor_role=actor_role,
            )
            st = str(res.get("status") or "") if isinstance(res, dict) else ""
            if st == "forbidden":
                return {"toast": {"type": "error", "content": "Only authorized Owners may confirm this action."}}
            if st == "already_handled":
                return {"toast": {"type": "info", "content": "Already handled."}}
            if st == "expired":
                return {"toast": {"type": "warning", "content": "Confirmation expired."}}
            return {"toast": {"type": "success", "content": "Confirmed and synced to Yi Console."}}
        return {"toast": {"type": "info", "content": "Action received."}}

    if ev_type == "im.message.receive_v1":
        raw_msg = event.get("message")
        msg = raw_msg if isinstance(raw_msg, dict) else {}
        raw_sender = event.get("sender")
        sender = raw_sender if isinstance(raw_sender, dict) else {}
        raw_sender_id = sender.get("sender_id")
        sender_id_obj = raw_sender_id if isinstance(raw_sender_id, dict) else {}
        sender_open_id = str(sender_id_obj.get("open_id") or "")
        sender_type = str(sender.get("sender_type") or "user")
        # Ignore our own bot messages
        if feishu.bot_open_id and sender_open_id == feishu.bot_open_id:
            return {}

        mid = str(msg.get("message_id") or "")
        chat_id = str(msg.get("chat_id") or "")
        chat_type_raw = str(msg.get("chat_type") or "group")
        channel_type = "dm" if chat_type_raw == "p2p" else "group"
        feishu_thread_id = str(msg.get("thread_id") or "").strip()
        root_id = str(msg.get("root_id") or "").strip() or None
        parent_id = str(msg.get("parent_id") or "").strip() or None
        reply_to_id = parent_id or root_id
        if feishu_thread_id.startswith("omt_"):
            thread_id = feishu_thread_id
            is_thread_scoped = True
        else:
            thread_id = chat_id
            is_thread_scoped = False
        mtype = str(msg.get("message_type") or "text")
        raw_content = msg.get("content")
        text, attachments = parse_feishu_message(mtype, raw_content if isinstance(raw_content, str) else "", mid)

        raw_mentions = msg.get("mentions")
        mentions = raw_mentions if isinstance(raw_mentions, list) else []
        addressed = channel_type == "dm"
        sorted_mentions = sorted(
            (m for m in mentions if isinstance(m, dict)),
            key=lambda m: len(str(m.get("key") or "")),
            reverse=True,
        )
        for m in sorted_mentions:
            raw_mid = m.get("id")
            m_id_obj = raw_mid if isinstance(raw_mid, dict) else {}
            m_open = str(m_id_obj.get("open_id") or "")
            key = str(m.get("key") or "")
            m_name = str(m.get("name") or "")
            if key:
                text = text.replace(key, f"@{m_name}" if m_name else "")
            if feishu.bot_open_id and m_open == feishu.bot_open_id:
                addressed = True

        sender_role = "bot" if sender_type == "app" else "user"
        sender_name = await feishu.resolve_user_name(sender_open_id) if sender_role == "user" else sender_open_id
        try:
            occurred_at = int(msg.get("create_time") or 0) or int(time.time() * 1000)
        except (TypeError, ValueError):
            occurred_at = int(time.time() * 1000)

        await conn.push_event(
            event_id=mid,
            event_type="im.message.created",
            thread_id=thread_id,
            channel_id=chat_id,
            channel_type=channel_type,
            reply_to_id=reply_to_id,
            is_thread_scoped=is_thread_scoped,
            sender_id=sender_open_id,
            sender_name=sender_name,
            sender_role=sender_role,
            addressed=addressed,
            text=text.strip(),
            attachments=attachments,
            occurred_at=occurred_at,
            meta={"messageType": mtype, "chatType": chat_type_raw},
        )
    return {}


_event_tasks: Set[asyncio.Task[Any]] = set()
_ws_loop_task: Optional[asyncio.Task[None]] = None


def _spawn_supervised(coro: Awaitable[Any], label: str) -> asyncio.Task[Any]:
    task: asyncio.Task[Any] = asyncio.create_task(coro)  # type: ignore[arg-type]
    _event_tasks.add(task)

    def _done(t: asyncio.Task[Any]) -> None:
        _event_tasks.discard(t)
        if t.cancelled():
            return
        exc = t.exception()
        if exc is not None:
            sys.stderr.write(f"[feishu-bot] {label} error: {redact_urls_in_text(str(exc))}\n")
            sys.stderr.flush()

    task.add_done_callback(_done)
    return task


async def _send_ack(ws: BinaryWsClient, frame: Frame, code: int, resp_data: Dict[str, Any]) -> None:
    ack_payload = json.dumps(
        {"code": code, "data": base64.b64encode(json.dumps(resp_data).encode("utf-8")).decode("ascii")}
    ).encode("utf-8")
    ack = Frame(
        seq_id=frame.seq_id,
        log_id=frame.log_id,
        service=frame.service,
        method=1,
        headers=frame.headers,
        payload=ack_payload,
        log_id_new=frame.log_id_new,
    )
    try:
        await ws.send_binary(ack.encode())
    except Exception as exc:
        sys.stderr.write(f"[feishu-bot] failed to send ACK frame: {exc}\n")
        sys.stderr.flush()


async def _dispatch_data_frame(ws: BinaryWsClient, frame: Frame, raw_payload: bytes) -> None:
    try:
        payload_obj = json.loads(raw_payload.decode("utf-8"))
        if not isinstance(payload_obj, dict):
            raise ValueError("Feishu event payload must be a JSON object")
    except Exception as exc:
        sys.stderr.write(f"[feishu-bot] invalid event payload: {exc}\n")
        sys.stderr.flush()
        await _send_ack(ws, frame, 500, {})
        return

    hmap = frame.header_map()
    raw_header = payload_obj.get("header")
    ev_type = str(raw_header.get("event_type") or "") if isinstance(raw_header, dict) else ""
    is_sync_card = ev_type == "card.action.trigger" or hmap.get("type") == "card"

    if is_sync_card:
        try:
            resp_data = await handle_feishu_event(payload_obj)
            await _send_ack(ws, frame, 200, resp_data)
        except Exception as exc:
            sys.stderr.write(f"[feishu-bot] card action handler error: {exc}\n")
            sys.stderr.flush()
            await _send_ack(ws, frame, 500, {})
        return

    # Async events (e.g. im.message.receive_v1): wait briefly for fast failures so Feishu can retry,
    # while guaranteeing an ACK within Feishu's 3-second window as heavy work continues in the background.
    work = _spawn_supervised(handle_feishu_event(payload_obj), f"event({ev_type or 'unknown'})")
    try:
        await asyncio.wait_for(asyncio.shield(work), timeout=ASYNC_EVENT_ACK_BUDGET_SEC)
    except asyncio.TimeoutError:
        await _send_ack(ws, frame, 200, {})
        return
    except Exception as exc:
        sys.stderr.write(f"[feishu-bot] event handler error: {exc}\n")
        sys.stderr.flush()
        await _send_ack(ws, frame, 500, {})
        return
    await _send_ack(ws, frame, 200, {})


async def feishu_ws_loop() -> None:
    if not feishu.app_id or not feishu.app_secret:
        await conn.report_status("degraded", "Configure appId & appSecret to start Feishu long-connection")
        return
    try:
        _ = feishu.domain
    except ValueError as exc:
        await conn.report_status("error", str(exc))
        return

    backoff = 2.0
    while True:
        ws: Optional[BinaryWsClient] = None
        assembler = FrameAssembler(ttl_sec=30.0)
        try:
            if not feishu.bot_open_id:
                await feishu.load_bot_info()
            ep = await feishu.fetch_ws_endpoint()
            ws_url = str(ep.get("URL") or "")
            parsed = urllib.parse.urlparse(ws_url)
            if parsed.scheme.lower() != "wss" or not parsed.hostname:
                raise ValueError(
                    f"Feishu WS endpoint must use wss:// with a valid hostname, got {redact_url_query(ws_url)!r}"
                )
            client_cfg = ep.get("ClientConfig") or {}
            ping_sec = max(30, int(client_cfg.get("PingInterval") or 90))
            recv_timeout = max(ping_sec * 2 + 30, 120)
            qs = urllib.parse.parse_qs(parsed.query)
            service_id = int((qs.get("service_id") or ["0"])[0])
            ws = await BinaryWsClient.connect(ws_url, max_size=WS_MAX_FRAME_BYTES)
            backoff = 2.0
            await conn.report_status("ok", f"Feishu WS connected (bot={feishu.bot_open_id or 'ready'})")

            async def pinger() -> None:
                assert ws is not None
                while True:
                    await asyncio.sleep(ping_sec)
                    f = Frame(service=service_id, method=0, headers=[("type", "ping")])
                    await ws.send_binary(f.encode())

            ping_task = asyncio.create_task(pinger())
            try:
                while True:
                    recv_task = asyncio.create_task(asyncio.wait_for(ws.recv_message(), timeout=recv_timeout))
                    done, _ = await asyncio.wait({recv_task, ping_task}, return_when=asyncio.FIRST_COMPLETED)
                    if ping_task in done:
                        recv_task.cancel()
                        with contextlib.suppress(asyncio.CancelledError, Exception):
                            await recv_task
                        exc = ping_task.exception() if not ping_task.cancelled() else None
                        raise exc or ConnectionError("Feishu WS ping task stopped unexpectedly")
                    pkt = recv_task.result()
                    if pkt is None:
                        break
                    _op, raw = pkt
                    frame = Frame.decode(raw)
                    if frame.method == 0:
                        continue  # pong / control
                    if frame.method == 1:
                        try:
                            combined = assembler.combine(frame)
                        except Exception as exc:
                            sys.stderr.write(f"[feishu-bot] frame reassembly error: {exc}\n")
                            sys.stderr.flush()
                            await _send_ack(ws, frame, 500, {})
                            continue
                        if combined is None:
                            continue  # Waiting for remaining fragments
                        _spawn_supervised(_dispatch_data_frame(ws, frame, combined), "dispatch_data_frame")
            finally:
                ping_task.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await ping_task
        except Exception as exc:
            safe_err = redact_urls_in_text(str(exc))
            sys.stderr.write(f"[feishu-bot] long-connection error: {safe_err}\n")
            sys.stderr.flush()
            try:
                await conn.report_status("degraded", f"Reconnecting Feishu WS: {safe_err[:120]}")
            except Exception:
                pass
        finally:
            if ws:
                await ws.close()
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2.0, 30.0)


@conn.on_ready
async def on_ready() -> None:
    global _ws_loop_task
    if _ws_loop_task is not None and not _ws_loop_task.done():
        return
    _ws_loop_task = asyncio.create_task(feishu_ws_loop())


def _check_config() -> int:
    cfg = conn.config if isinstance(conn.config, dict) else {}
    app_id = str(cfg.get("appId") or os.environ.get("FEISHU_APP_ID") or "").strip()
    app_secret = str(cfg.get("appSecret") or os.environ.get("FEISHU_APP_SECRET") or "").strip()
    raw_domain = str(cfg.get("domain") or os.environ.get("FEISHU_DOMAIN") or "https://open.feishu.cn")
    if not app_id or not app_secret:
        print(json.dumps({"ok": False, "error": "App ID and App Secret are required"}))
        return 1
    try:
        domain = validate_feishu_domain(raw_domain)
    except ValueError as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        return 1
    try:
        req = urllib.request.Request(
            f"{domain}/open-apis/auth/v3/tenant_access_token/internal",
            data=json.dumps({"app_id": app_id, "app_secret": app_secret}).encode("utf-8"),
            headers={"Content-Type": "application/json; charset=utf-8"},
            method="POST",
        )
        with _NO_REDIRECT_OPENER.open(req, timeout=8) as resp:
            body = json.loads(resp.read(1024 * 1024).decode("utf-8"))
        if isinstance(body, dict) and body.get("code") == 0 and body.get("tenant_access_token"):
            print(json.dumps({"ok": True, "detail": "Feishu credentials verified"}))
            return 0
        if isinstance(body, dict):
            msg = body.get("msg") or f"Feishu error code {body.get('code')}"
        else:
            msg = "Unexpected non-object response from Feishu API"
        print(json.dumps({"ok": False, "error": f"Feishu rejected credentials: {msg}"}))
        return 1
    except urllib.error.HTTPError as exc:
        err_text = ""
        try:
            if exc.fp is not None:
                err_text = exc.read(4096).decode("utf-8", errors="replace")
        except Exception:
            err_text = ""
        err_obj: Any = None
        if err_text.strip():
            try:
                err_obj = json.loads(err_text)
            except Exception:
                err_obj = None
        if isinstance(err_obj, dict) and (err_obj.get("code") is not None or err_obj.get("msg")):
            code = err_obj.get("code")
            msg = str(err_obj.get("msg") or "").strip()
            detail = f"{msg} (code {code})" if (msg and code is not None) else (msg or f"code {code}")
            prefix = "Feishu rejected credentials" if 400 <= exc.code < 500 else f"Feishu API error (HTTP {exc.code})"
            print(json.dumps({"ok": False, "error": f"{prefix}: {detail}"}))
        else:
            snippet = redact_urls_in_text(err_text.strip()[:300]) or str(exc.reason or "")
            print(json.dumps({"ok": False, "error": f"Feishu API returned HTTP {exc.code}: {snippet}"}))
        return 1
    except Exception as exc:
        print(json.dumps({"ok": False, "error": f"Unable to reach Feishu API: {redact_urls_in_text(str(exc))}"}))
        return 1


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        raise SystemExit(_check_config())
    asyncio.run(conn.run())
