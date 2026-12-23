"""Feishu / Lark Open Platform HTTP & Hosted MCP client (zero third-party dependencies).

Features:
- No-redirect HTTPS/TLS client with macOS python.org CA bundle fallback
- Strict domain validation with explicit loopback test hook (`YI_FEISHU_ALLOW_LOOPBACK_HTTP=1`)
- `PinnedHTTPSConnection` (Layer 3 SSRF + DNS Rebinding defense)
- Dual TAT (Tenant Access Token) and UAT (User Access Token) requests with single-retry auto refresh
- Multipart/form-data builder for IM image/file/Drive/Task uploads
- Official Feishu Hosted MCP (`https://mcp.feishu.cn/mcp`) JSON + SSE dual-response client with
  strict domain allowlist derivation and error code propagation
"""

from __future__ import annotations

import asyncio
import contextlib
import http.client
import ipaddress
import json
import os
import re
import secrets
import socket
import ssl
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import OrderedDict
from typing import Any, Callable, Dict, List, Optional, Tuple

FEISHU_ID_RE = re.compile(r"\A[A-Za-z0-9_-]{1,128}\Z")
_PATH_SEG_STRICT_RE = re.compile(r"\A[A-Za-z0-9_-]{1,256}\Z")
_PATH_SEG_EMAIL_RE = re.compile(r"\A[A-Za-z0-9._@+-]{1,256}\Z")
AUTH_EXPIRED_CODES = frozenset({99991661, 99991663, 99991664})
UAT_EXPIRED_CODES = frozenset({99991668, 99991677})
APP_SCOPE_MISSING_CODE = 99991672
USER_SCOPE_MISSING_CODE = 99991679
# 5.5 MiB raw (~7.33 MiB Base64), staying safely under the 8 MiB YCP WS message limit.
MAX_INLINE_MEDIA_BYTES = 11 * 512 * 1024
DEFAULT_MAX_MEDIA_BYTES = MAX_INLINE_MEDIA_BYTES
MAX_ALLOWED_MEDIA_BYTES = MAX_INLINE_MEDIA_BYTES
NEGATIVE_NAME_CACHE_TTL_SEC = 600.0
NEGATIVE_NAME_CACHE_MAX_ENTRIES = 500
NAME_CACHE_MAX_ENTRIES = 2000
CHAT_TYPE_CACHE_MAX_ENTRIES = 2000
_CGNAT_NET = ipaddress.IPv4Network("100.64.0.0/10")
_NAT64_NETS = (
    ipaddress.IPv6Network("64:ff9b::/96"),
    ipaddress.IPv6Network("64:ff9b:1::/48"),
)
_URL_QUERY_RE = re.compile(r"((?:wss?|https?)://[^\s'\"<>?#]+)\?[^\s'\"<>#]+", re.IGNORECASE)
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "::1", "localhost"})


def is_loopback_http_allowed() -> bool:
    return os.environ.get("YI_FEISHU_ALLOW_LOOPBACK_HTTP", "").strip() == "1"


def is_loopback_host(host: Optional[str]) -> bool:
    if not host:
        return False
    return host.strip().lower().strip("[]") in _LOOPBACK_HOSTS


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


def build_ssl_context() -> ssl.SSLContext:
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


_SSL_CONTEXT = build_ssl_context()
_NO_REDIRECT_OPENER = urllib.request.build_opener(
    NoRedirectHandler,
    urllib.request.HTTPSHandler(context=_SSL_CONTEXT),
)


def validate_feishu_id(value: Any, field_name: str = "id") -> str:
    """Strictly validate Feishu identifiers before interpolating into URLs."""
    if not isinstance(value, str) or value in (".", "..") or not FEISHU_ID_RE.fullmatch(value):
        raise ValueError(f"Invalid Feishu {field_name}: {value!r}")
    return value


def validate_path_segment(
    value: Any,
    field_name: str = "id",
    *,
    allow_email_chars: bool = False,
) -> str:
    """Validate a single URL path segment against `.`/`..` traversal, delimiters, and control chars."""
    if not isinstance(value, str):
        raise ValueError(f"Invalid Feishu {field_name}: {value!r}")
    if not value or len(value) > 256:
        raise ValueError(f"Invalid Feishu {field_name}: {value!r}")
    if value in (".", "..") or ".." in value:
        raise ValueError(f"Path traversal segment forbidden in {field_name}: {value!r}")
    if any(ch in value for ch in ("/", "\\", "?", "#", "%")) or any(ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in value):
        raise ValueError(f"Forbidden path characters in {field_name}: {value!r}")
    pattern = _PATH_SEG_EMAIL_RE if allow_email_chars else _PATH_SEG_STRICT_RE
    if not pattern.fullmatch(value):
        raise ValueError(f"Invalid Feishu {field_name}: {value!r}")
    return value


def validate_feishu_domain(domain: str) -> str:
    """Ensure configured Feishu API domain uses https:// with a valid hostname and no path/query/fragment.

    Allows loopback `http://127.0.0.1|::1|localhost` ONLY when `YI_FEISHU_ALLOW_LOOPBACK_HTTP=1`.
    """
    raw = domain.strip()
    parsed = urllib.parse.urlparse(raw)
    scheme = parsed.scheme.lower()
    host = parsed.hostname
    if not host:
        raise ValueError(f"Feishu domain must include a non-empty hostname, got {domain!r}")
    if scheme != "https":
        if not (scheme == "http" and is_loopback_http_allowed() and is_loopback_host(host)):
            raise ValueError(f"Feishu domain must use https:// with a non-empty hostname, got {domain!r}")
    if parsed.username or parsed.password or parsed.params or parsed.query or parsed.fragment:
        raise ValueError(f"Feishu domain must not include credentials, params, query, or fragment: {domain!r}")
    if parsed.path not in ("", "/"):
        raise ValueError(f"Feishu domain must not include a path: {domain!r}")
    _ = parsed.port
    return raw.rstrip("/")


def derive_accounts_base(domain: str) -> str:
    """Derive RFC 8628 Device Authorization base URL from API domain."""
    if is_loopback_http_allowed():
        mock_acc = os.environ.get("YI_FEISHU_MOCK_ACCOUNTS_URL", "").strip()
        if mock_acc:
            parsed_m = urllib.parse.urlparse(mock_acc)
            if parsed_m.scheme.lower() in ("http", "https") and is_loopback_host(parsed_m.hostname):
                return mock_acc.rstrip("/")
    parsed = urllib.parse.urlparse(domain)
    host = (parsed.hostname or "").lower()
    port_suffix = f":{parsed.port}" if parsed.port else ""
    if host == "open.feishu.cn":
        return f"https://accounts.feishu.cn{port_suffix}"
    if host == "open.larksuite.com":
        return f"https://accounts.larksuite.com{port_suffix}"
    if host.startswith("open.") and len(host) > 5:
        return f"{parsed.scheme}://accounts.{host[5:]}{port_suffix}"
    return domain.rstrip("/")


def derive_hosted_mcp_url(domain: str) -> Optional[str]:
    """Strict allowlist derivation for Feishu official hosted MCP endpoint.

    Returns `None` for private/unknown domains so `X-Lark-MCP-UAT` is NEVER sent to unverified hosts.
    """
    if is_loopback_http_allowed():
        mock_mcp = os.environ.get("YI_FEISHU_MOCK_MCP_URL", "").strip()
        if mock_mcp:
            parsed_m = urllib.parse.urlparse(mock_mcp)
            if parsed_m.scheme.lower() in ("http", "https") and is_loopback_host(parsed_m.hostname):
                return mock_mcp
    norm = domain.rstrip("/").lower()
    if norm == "https://open.feishu.cn":
        return "https://mcp.feishu.cn/mcp"
    if norm == "https://open.larksuite.com":
        return "https://mcp.larksuite.com/mcp"
    return None


def _is_ip_public(ip_str: str) -> bool:
    if not isinstance(ip_str, str):
        return False
    raw = ip_str.strip()
    if not raw or "%" in raw:
        return False
    try:
        ip = ipaddress.ip_address(raw)
    except ValueError:
        return False
    if isinstance(ip, ipaddress.IPv6Address):
        if getattr(ip, "scope_id", None):
            return False
        if ip.ipv4_mapped is not None:
            ip = ip.ipv4_mapped
        else:
            if ip.sixtofour is not None or ip.teredo is not None:
                return False
            if any(ip in net for net in _NAT64_NETS):
                return False
    if isinstance(ip, ipaddress.IPv4Address) and ip in _CGNAT_NET:
        return False
    return bool(
        ip.is_global
        and not (
            ip.is_private
            or ip.is_loopback
            or ip.is_link_local
            or ip.is_multicast
            or ip.is_reserved
            or ip.is_unspecified
        )
    )


def resolve_and_validate_remote_url(url: str) -> Tuple[str, str, int, str, str]:
    """Layer 3 SSRF validation returning `(scheme, original_host, port, pinned_ip, path_and_query)`."""
    parsed = urllib.parse.urlsplit(url.strip())
    scheme = parsed.scheme.lower()
    host = parsed.hostname
    if not host:
        raise ValueError("Remote URL must include a hostname")
    if parsed.username or parsed.password:
        raise ValueError("Remote URL must not include embedded credentials")
    allow_loopback = is_loopback_http_allowed() and is_loopback_host(host)
    if scheme != "https" and not (scheme == "http" and allow_loopback):
        raise ValueError(f"Remote media URL must use https:// (got {scheme!r})")
    port = parsed.port or (443 if scheme == "https" else 80)
    infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    if not infos:
        raise ValueError(f"Could not resolve hostname: {host}")
    pinned_ip: Optional[str] = None
    for family, _st, _pr, _cn, sockaddr in infos:
        ip_str = str(sockaddr[0])
        if not allow_loopback and not _is_ip_public(ip_str):
            raise ValueError(f"Remote URL resolved to forbidden non-public IP address ({ip_str})")
        if pinned_ip is None:
            pinned_ip = ip_str
    if not pinned_ip:
        raise ValueError(f"No valid IP address resolved for {host}")
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    return scheme, host, port, pinned_ip, path


class PinnedHTTPSConnection(http.client.HTTPSConnection):
    """HTTPSConnection that dials a pre-validated IP directly while preserving TLS SNI and Host header,
    eliminating DNS Rebinding TOCTOU races."""

    def __init__(
        self,
        original_host: str,
        port: int,
        pinned_ip: str,
        *,
        timeout: float = 20.0,
        context: Optional[ssl.SSLContext] = None,
    ) -> None:
        self._pinned_ip = pinned_ip
        self._original_host = original_host
        super().__init__(original_host, port=port, timeout=timeout, context=context or _SSL_CONTEXT)

    def connect(self) -> None:
        raw_sock = socket.create_connection((self._pinned_ip, self.port), self.timeout)
        try:
            self.sock = self._context.wrap_socket(raw_sock, server_hostname=self._original_host)
        except BaseException:
            raw_sock.close()
            raise


class PinnedHTTPConnection(http.client.HTTPConnection):
    """HTTPConnection pinning TCP dial to a pre-validated loopback IP (used only when loopback test mode is active)."""

    def __init__(self, original_host: str, port: int, pinned_ip: str, *, timeout: float = 20.0) -> None:
        self._pinned_ip = pinned_ip
        super().__init__(original_host, port=port, timeout=timeout)

    def connect(self) -> None:
        self.sock = socket.create_connection((self._pinned_ip, self.port), self.timeout)


def fetch_pinned_remote_bytes(url: str, *, max_bytes: int, timeout: float = 20.0) -> Tuple[bytes, str]:
    """Download a remote media URL using DNS-pinned TCP/TLS with redirects disabled and strict byte cap."""
    scheme, host, port, pinned_ip, path = resolve_and_validate_remote_url(url)
    conn: http.client.HTTPConnection
    if scheme == "https":
        conn = PinnedHTTPSConnection(host, port, pinned_ip, timeout=timeout, context=_SSL_CONTEXT)
    else:
        conn = PinnedHTTPConnection(host, port, pinned_ip, timeout=timeout)
    try:
        host_hdr = f"[{host}]" if ":" in host else host
        if (scheme == "https" and port != 443) or (scheme == "http" and port != 80):
            host_hdr = f"{host_hdr}:{port}"
        conn.request("GET", path, headers={"Host": host_hdr, "User-Agent": "YiConsole-Feishu/2.0"})
        resp = conn.getresponse()
        if 300 <= resp.status < 400:
            raise ValueError(f"HTTP redirect ({resp.status}) is not allowed for remote media URL")
        if resp.status < 200 or resp.status >= 300:
            raise ValueError(f"Remote URL returned HTTP {resp.status}")
        cl = resp.getheader("Content-Length")
        if cl is not None:
            try:
                if int(cl.strip()) > max_bytes:
                    raise ValueError(f"Remote media exceeds maxBytes ({max_bytes})")
            except ValueError as exc:
                if "maxBytes" in str(exc):
                    raise
        chunks: List[bytes] = []
        total = 0
        while True:
            chunk = resp.read(65536)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                raise ValueError(f"Remote media exceeds maxBytes ({max_bytes})")
            chunks.append(chunk)
        mime = resp.getheader("Content-Type", "application/octet-stream").split(";", 1)[0].strip()
        return b"".join(chunks), mime or "application/octet-stream"
    finally:
        conn.close()


def encode_multipart_form(
    fields: Dict[str, str],
    file_field: str,
    file_name: str,
    file_bytes: bytes,
    content_type: str = "application/octet-stream",
) -> Tuple[bytes, str]:
    boundary = f"----YiFeishuBoundary{secrets.token_hex(12)}"
    parts: List[bytes] = []
    for k, v in fields.items():
        parts.append(f"--{boundary}\r\n".encode("utf-8"))
        parts.append(f'Content-Disposition: form-data; name="{k}"\r\n\r\n'.encode("utf-8"))
        parts.append(str(v).encode("utf-8"))
        parts.append(b"\r\n")
    safe_name = file_name.replace('"', "_").replace("\r", "").replace("\n", "")
    parts.append(f"--{boundary}\r\n".encode("utf-8"))
    parts.append(
        f'Content-Disposition: form-data; name="{file_field}"; filename="{safe_name}"\r\n'
        f"Content-Type: {content_type}\r\n\r\n".encode("utf-8")
    )
    parts.append(file_bytes)
    parts.append(f"\r\n--{boundary}--\r\n".encode("utf-8"))
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


def _parse_retry_after(headers: Any) -> Optional[int]:
    if not headers:
        return None
    raw = headers.get("Retry-After")
    if not raw:
        return None
    try:
        return max(1, int(float(str(raw).strip())))
    except (TypeError, ValueError):
        return None


class FeishuHttpError(RuntimeError):
    def __init__(self, status_code: int, body: str, *, retry_after_sec: Optional[int] = None) -> None:
        self.status_code = status_code
        self.body = body
        self.retry_after_sec = retry_after_sec
        self.api_code: Optional[int] = None
        self.api_msg: str = ""
        try:
            obj = json.loads(body)
            if isinstance(obj, dict):
                if isinstance(obj.get("code"), int):
                    self.api_code = obj["code"]
                self.api_msg = str(obj.get("msg") or "")
        except Exception:
            pass
        super().__init__(f"Feishu HTTP {status_code}: {body[:300]}")


class FeishuApiError(RuntimeError):
    def __init__(
        self,
        code: int,
        msg: str,
        path: str = "",
        raw: Optional[Dict[str, Any]] = None,
        *,
        missing_scopes: Optional[List[str]] = None,
        http_status: Optional[int] = None,
        retry_after_sec: Optional[int] = None,
    ) -> None:
        self.code = code
        self.msg = msg
        self.path = path
        self.raw = raw or {}
        self.http_status = http_status
        self.retry_after_sec = retry_after_sec
        self.missing_scopes = missing_scopes or _extract_scopes_from_error(raw or {}, msg)
        super().__init__(f"Feishu API {path} error {code}: {msg}")


_SCOPE_NAME_RE = re.compile(r"\b[a-z][a-z0-9_]+:[a-z0-9_.:]+\b")


def _extract_scopes_from_error(raw: Dict[str, Any], msg: str) -> List[str]:
    scopes: List[str] = []
    seen = set()
    err = raw.get("error")
    if isinstance(err, dict):
        pv = err.get("permission_violations")
        if isinstance(pv, list):
            for item in pv:
                if isinstance(item, dict) and item.get("subject"):
                    s = str(item["subject"]).strip()
                    if s and s not in seen:
                        seen.add(s)
                        scopes.append(s)
    for m in _SCOPE_NAME_RE.findall(msg or ""):
        if m not in seen and ":" in m and not m.startswith("http"):
            seen.add(m)
            scopes.append(m)
    return scopes


def parse_sse_jsonrpc(raw_text: str, expected_id: Any) -> Dict[str, Any]:
    """Parse an MCP `text/event-stream` response body into the matching JSON-RPC object."""
    data_lines: List[str] = []
    last_obj: Optional[Dict[str, Any]] = None

    def _flush() -> Optional[Dict[str, Any]]:
        nonlocal last_obj
        if not data_lines:
            return None
        joined = "\n".join(data_lines).strip()
        data_lines.clear()
        if not joined or joined == "[DONE]":
            return None
        try:
            obj = json.loads(joined)
        except Exception:
            return None
        if not isinstance(obj, dict) or "method" in obj:
            return None
        last_obj = obj
        if expected_id is not None and obj.get("id") == expected_id:
            return obj
        return None

    for line in raw_text.splitlines():
        trimmed = line.rstrip("\r")
        if not trimmed:
            matched = _flush()
            if matched is not None:
                return matched
            continue
        if trimmed.startswith("data:"):
            part = trimmed[5:]
            if part.startswith(" "):
                part = part[1:]
            data_lines.append(part)
    matched = _flush()
    if matched is not None:
        return matched
    if last_obj is not None:
        return last_obj
    raise RuntimeError("Feishu hosted MCP SSE stream yielded no JSON-RPC payload")


def _extract_feishu_code_from_mcp_result(obj: Any) -> Optional[Tuple[int, str, Dict[str, Any]]]:
    if isinstance(obj, dict):
        if isinstance(obj.get("code"), int) and obj["code"] != 0:
            return obj["code"], str(obj.get("msg") or obj.get("message") or ""), obj
        err = obj.get("error")
        if isinstance(err, dict):
            code = err.get("code")
            msg = str(err.get("message") or err.get("msg") or "")
            if isinstance(code, int) and code in (99991668, 99991677, 99991672, 99991679):
                return code, msg, obj
            m = re.search(r"\b(99991668|99991677|99991672|99991679)\b", msg)
            if m:
                return int(m.group(1)), msg, obj
        content = obj.get("content")
        if isinstance(content, list):
            for item in content:
                if isinstance(item, dict) and isinstance(item.get("text"), str):
                    txt = item["text"]
                    try:
                        inner = json.loads(txt)
                        found = _extract_feishu_code_from_mcp_result(inner)
                        if found:
                            return found
                    except Exception:
                        pass
                    m = re.search(r"\b(99991668|99991677|99991672|99991679)\b", txt)
                    if m:
                        return int(m.group(1)), txt[:300], obj
    return None


class FeishuClient:
    def __init__(self, config_getter: Optional[Callable[[], Dict[str, Any]]] = None, kv_getter: Any = None, kv_setter: Any = None) -> None:
        self._config_getter = config_getter
        self._kv_getter = kv_getter
        self._kv_setter = kv_setter
        self._token: str = ""
        self._token_exp: float = 0.0
        self._token_lock: Optional[asyncio.Lock] = None
        self._token_lock_loop: Optional[asyncio.AbstractEventLoop] = None
        self.bot_open_id: str = ""
        self._name_cache: "OrderedDict[str, str]" = OrderedDict()
        self._name_neg_cache: Dict[str, float] = {}
        self._chat_type_cache: "OrderedDict[str, str]" = OrderedDict()

    def bind_connector(self, conn: Any) -> None:
        self._config_getter = lambda: conn.config if isinstance(conn.config, dict) else {}
        self._kv_getter = conn.kv_get
        self._kv_setter = conn.kv_set

    def _current_config(self) -> Dict[str, Any]:
        if self._config_getter is not None:
            cfg = self._config_getter()
            return cfg if isinstance(cfg, dict) else {}
        return {}

    def cfg_str(self, key: str, env_key: str, default: str = "") -> str:
        cfg = self._current_config()
        val = cfg.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
        return os.environ.get(env_key, default).strip()

    def cfg_bool(self, key: str, default: bool = False) -> bool:
        cfg = self._current_config()
        val = cfg.get(key)
        if isinstance(val, bool):
            return val
        if isinstance(val, str):
            low = val.strip().lower()
            if low in ("true", "1", "yes"):
                return True
            if low in ("false", "0", "no"):
                return False
        return default

    def cfg_int(self, key: str, default: int) -> int:
        cfg = self._current_config()
        val = cfg.get(key)
        try:
            if val is not None:
                return int(val)
        except (TypeError, ValueError):
            pass
        return default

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
        return self.cfg_str("appId", "FEISHU_APP_ID")

    @property
    def app_secret(self) -> str:
        return self.cfg_str("appSecret", "FEISHU_APP_SECRET")

    @property
    def domain(self) -> str:
        return validate_feishu_domain(self.cfg_str("domain", "FEISHU_DOMAIN", "https://open.feishu.cn"))

    def _http_sync(
        self,
        method: str,
        url: str,
        body: Optional[Any] = None,
        headers: Optional[Dict[str, str]] = None,
        raw_bytes: bool = False,
        max_bytes: Optional[int] = None,
        timeout: float = 20.0,
    ) -> Any:
        if isinstance(body, (bytes, bytearray)):
            data = bytes(body)
            req_headers: Dict[str, str] = {}
        elif body is not None:
            data = json.dumps(body, ensure_ascii=False).encode("utf-8")
            req_headers = {"Content-Type": "application/json; charset=utf-8"}
        else:
            data = None
            req_headers = {"Content-Type": "application/json; charset=utf-8"}
        if headers:
            req_headers.update(headers)
        req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
        effective_limit = max_bytes if max_bytes is not None else (16 * 1024 * 1024)
        try:
            with _NO_REDIRECT_OPENER.open(req, timeout=timeout) as resp:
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
                ct = resp.headers.get("Content-Type", "application/octet-stream")
                if raw_bytes:
                    return raw, ct
                return json.loads(raw.decode("utf-8"))
        except urllib.error.HTTPError as e:
            try:
                err_body = ""
                try:
                    if e.fp is not None:
                        err_body = e.read(4096).decode("utf-8", errors="replace")
                except Exception:
                    err_body = ""
                if not err_body.strip():
                    err_body = str(e.reason or "")
                retry_after = _parse_retry_after(e.headers)
                raise FeishuHttpError(e.code, err_body, retry_after_sec=retry_after) from e
            finally:
                with contextlib.suppress(Exception):
                    e.close()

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
                raise FeishuApiError(int(res.get("code") or -1), str(res.get("msg") or "auth failed"), "/open-apis/auth/v3/tenant_access_token/internal", res)
            self._token = str(res["tenant_access_token"])
            self._token_exp = now + float(res.get("expire", 7200))
            return self._token

    @staticmethod
    def _is_auth_expired_http(exc: FeishuHttpError) -> bool:
        if exc.status_code == 401:
            return True
        if exc.api_code in AUTH_EXPIRED_CODES:
            return True
        return False

    async def api(
        self,
        method: str,
        path: str,
        body: Optional[Dict[str, Any]] = None,
        *,
        token_override: Optional[str] = None,
        query: Optional[Dict[str, Any]] = None,
        headers: Optional[Dict[str, str]] = None,
        timeout: float = 20.0,
    ) -> Dict[str, Any]:
        domain = self.domain
        full_path = path
        if query:
            pairs: List[Tuple[str, str]] = []
            for k, v in query.items():
                if v is None:
                    continue
                if isinstance(v, (list, tuple)):
                    for item in v:
                        pairs.append((str(k), str(item)))
                elif isinstance(v, bool):
                    pairs.append((str(k), "true" if v else "false"))
                else:
                    pairs.append((str(k), str(v)))
            if pairs:
                sep = "&" if "?" in full_path else "?"
                full_path = f"{full_path}{sep}{urllib.parse.urlencode(pairs)}"

        if token_override:
            req_headers = {"Authorization": f"Bearer {token_override}"}
            if headers:
                req_headers.update(headers)
            try:
                if timeout == 20.0:
                    res = await asyncio.to_thread(
                        self._http_sync,
                        method,
                        f"{domain}{full_path}",
                        body,
                        req_headers,
                        False,
                        None,
                    )
                else:
                    res = await asyncio.to_thread(
                        self._http_sync,
                        method,
                        f"{domain}{full_path}",
                        body,
                        req_headers,
                        False,
                        None,
                        timeout,
                    )
            except FeishuHttpError as exc:
                if exc.api_code is not None:
                    raw = {}
                    try:
                        raw = json.loads(exc.body)
                    except Exception:
                        pass
                    raise FeishuApiError(
                        exc.api_code,
                        exc.api_msg or str(exc),
                        full_path,
                        raw,
                        http_status=exc.status_code,
                        retry_after_sec=exc.retry_after_sec,
                    ) from exc
                raise
            if isinstance(res, dict) and res.get("code", 0) != 0:
                raise FeishuApiError(int(res.get("code") or -1), str(res.get("msg") or ""), full_path, res)
            return res if isinstance(res, dict) else {"code": 0, "data": res}

        for attempt in range(2):
            tok = await self.tenant_token()
            req_headers = {"Authorization": f"Bearer {tok}"}
            if headers:
                req_headers.update(headers)
            try:
                if timeout == 20.0:
                    res = await asyncio.to_thread(
                        self._http_sync,
                        method,
                        f"{domain}{full_path}",
                        body,
                        req_headers,
                        False,
                        None,
                    )
                else:
                    res = await asyncio.to_thread(
                        self._http_sync,
                        method,
                        f"{domain}{full_path}",
                        body,
                        req_headers,
                        False,
                        None,
                        timeout,
                    )
            except FeishuHttpError as exc:
                if attempt == 0 and self._is_auth_expired_http(exc):
                    self.invalidate_token(tok)
                    continue
                if exc.api_code is not None:
                    raw = {}
                    try:
                        raw = json.loads(exc.body)
                    except Exception:
                        pass
                    raise FeishuApiError(
                        exc.api_code,
                        exc.api_msg or str(exc),
                        full_path,
                        raw,
                        http_status=exc.status_code,
                        retry_after_sec=exc.retry_after_sec,
                    ) from exc
                raise
            if isinstance(res, dict) and res.get("code", 0) != 0:
                if attempt == 0 and res.get("code") in AUTH_EXPIRED_CODES:
                    self.invalidate_token(tok)
                    continue
                raise FeishuApiError(int(res.get("code") or -1), str(res.get("msg") or ""), full_path, res)
            return res if isinstance(res, dict) else {"code": 0, "data": res}
        raise RuntimeError(f"Feishu API {full_path} failed after token refresh retry")

    async def upload_multipart(
        self,
        path: str,
        fields: Dict[str, str],
        file_field: str,
        file_name: str,
        file_bytes: bytes,
        *,
        content_type: str = "application/octet-stream",
        token_override: Optional[str] = None,
        timeout: float = 35.0,
    ) -> Dict[str, Any]:
        payload, ct = encode_multipart_form(fields, file_field, file_name, file_bytes, content_type)
        domain = self.domain
        url = f"{domain}{path}"
        if token_override:
            try:
                res = await asyncio.to_thread(
                    self._http_sync,
                    "POST",
                    url,
                    payload,
                    {"Authorization": f"Bearer {token_override}", "Content-Type": ct},
                    False,
                    None,
                    timeout,
                )
            except FeishuHttpError as exc:
                if exc.api_code is not None:
                    raise FeishuApiError(
                        exc.api_code,
                        exc.api_msg or str(exc),
                        path,
                        http_status=exc.status_code,
                        retry_after_sec=exc.retry_after_sec,
                    ) from exc
                raise
            if isinstance(res, dict) and res.get("code", 0) != 0:
                raise FeishuApiError(int(res.get("code") or -1), str(res.get("msg") or ""), path, res)
            return res

        for attempt in range(2):
            tok = await self.tenant_token()
            try:
                res = await asyncio.to_thread(
                    self._http_sync,
                    "POST",
                    url,
                    payload,
                    {"Authorization": f"Bearer {tok}", "Content-Type": ct},
                    False,
                    None,
                    timeout,
                )
            except FeishuHttpError as exc:
                if attempt == 0 and self._is_auth_expired_http(exc):
                    self.invalidate_token(tok)
                    continue
                if exc.api_code is not None:
                    raise FeishuApiError(
                        exc.api_code,
                        exc.api_msg or str(exc),
                        path,
                        http_status=exc.status_code,
                        retry_after_sec=exc.retry_after_sec,
                    ) from exc
                raise
            if isinstance(res, dict) and res.get("code", 0) != 0:
                if attempt == 0 and res.get("code") in AUTH_EXPIRED_CODES:
                    self.invalidate_token(tok)
                    continue
                raise FeishuApiError(int(res.get("code") or -1), str(res.get("msg") or ""), path, res)
            return res
        raise RuntimeError(f"Feishu multipart upload {path} failed after token refresh retry")

    async def download_raw_path(
        self,
        path: str,
        *,
        token_override: Optional[str] = None,
        max_bytes: int = 30 * 1024 * 1024,
        timeout: float = 35.0,
    ) -> Tuple[bytes, str]:
        domain = self.domain
        url = f"{domain}{path}"
        if token_override:
            try:
                return await asyncio.to_thread(
                    self._http_sync,
                    "GET",
                    url,
                    None,
                    {"Authorization": f"Bearer {token_override}"},
                    True,
                    max_bytes,
                    timeout,
                )
            except FeishuHttpError as exc:
                if exc.api_code is not None:
                    raise FeishuApiError(
                        exc.api_code,
                        exc.api_msg or str(exc),
                        path,
                        http_status=exc.status_code,
                        retry_after_sec=exc.retry_after_sec,
                    ) from exc
                raise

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
                    timeout,
                )
            except FeishuHttpError as exc:
                if attempt == 0 and self._is_auth_expired_http(exc):
                    self.invalidate_token(tok)
                    continue
                if exc.api_code is not None:
                    raise FeishuApiError(
                        exc.api_code,
                        exc.api_msg or str(exc),
                        path,
                        http_status=exc.status_code,
                        retry_after_sec=exc.retry_after_sec,
                    ) from exc
                raise
        raise RuntimeError(f"Feishu raw download {path} failed after retry")

    async def call_hosted_mcp(
        self,
        remote_tool: str,
        arguments: Dict[str, Any],
        uat_token: str,
        *,
        timeout: float = 35.0,
    ) -> Dict[str, Any]:
        """Call Feishu official hosted MCP (`https://mcp.feishu.cn/mcp`) with JSON + SSE dual parsing."""
        mcp_url = derive_hosted_mcp_url(self.domain)
        if not mcp_url:
            raise RuntimeError("Hosted Feishu MCP is unavailable for this API domain")
        req_id = int(time.time() * 1000) % 1_000_000_000
        rpc_body = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {"name": remote_tool, "arguments": arguments},
        }
        headers = {
            "Accept": "application/json, text/event-stream",
            "Content-Type": "application/json",
            "X-Lark-MCP-UAT": uat_token,
            "X-Lark-MCP-Allowed-Tools": remote_tool,
        }
        try:
            raw_bytes, ct = await asyncio.to_thread(
                self._http_sync,
                "POST",
                mcp_url,
                rpc_body,
                headers,
                True,
                16 * 1024 * 1024,
                timeout,
            )
        except FeishuHttpError as exc:
            found = None
            try:
                found = _extract_feishu_code_from_mcp_result(json.loads(exc.body))
            except Exception:
                m = re.search(r"\b(99991668|99991677|99991672|99991679)\b", exc.body)
                if m:
                    found = (int(m.group(1)), exc.body[:300], {})
            if found:
                raise FeishuApiError(found[0], found[1], f"mcp:{remote_tool}", found[2]) from exc
            raise

        text = raw_bytes.decode("utf-8", errors="replace")
        if "text/event-stream" in ct.lower() or text.lstrip().startswith("data:") or text.lstrip().startswith("event:"):
            rpc_resp = parse_sse_jsonrpc(text, req_id)
        else:
            rpc_resp = json.loads(text)

        found = _extract_feishu_code_from_mcp_result(rpc_resp)
        if found:
            raise FeishuApiError(found[0], found[1], f"mcp:{remote_tool}", found[2])
        if isinstance(rpc_resp, dict) and rpc_resp.get("error"):
            err = rpc_resp["error"]
            raise RuntimeError(f"Feishu MCP error: {err}")
        result = rpc_resp.get("result") if isinstance(rpc_resp, dict) else rpc_resp
        found_res = _extract_feishu_code_from_mcp_result(result)
        if found_res:
            raise FeishuApiError(found_res[0], found_res[1], f"mcp:{remote_tool}", found_res[2])
        if isinstance(result, dict) and result.get("isError"):
            content_list = result.get("content") or []
            err_txt = " ".join(str(c.get("text") or "") for c in content_list if isinstance(c, dict))
            raise RuntimeError(f"Feishu MCP tool `{remote_tool}` error: {err_txt[:300]}")
        # Unwrap MCP CallToolResult content[0].text JSON if present
        if isinstance(result, dict) and isinstance(result.get("content"), list):
            texts = [str(c.get("text") or "") for c in result["content"] if isinstance(c, dict) and c.get("type") == "text"]
            joined = "\n".join(texts).strip()
            if joined:
                try:
                    unwrapped = json.loads(joined)
                    if isinstance(unwrapped, dict):
                        return unwrapped
                    return {"data": unwrapped}
                except Exception:
                    return {"content": joined}
        return result if isinstance(result, dict) else {"result": result}

    async def fetch_ws_endpoint(self) -> Dict[str, Any]:
        domain = self.domain
        res = await asyncio.to_thread(
            self._http_sync,
            "POST",
            f"{domain}/callback/ws/endpoint",
            {"AppID": self.app_id, "AppSecret": self.app_secret},
            {"locale": "en"},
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

    def cache_user_name(self, open_id: str, name: str) -> None:
        if not open_id or not name:
            return
        self._name_cache[open_id] = name
        self._name_cache.move_to_end(open_id)
        while len(self._name_cache) > NAME_CACHE_MAX_ENTRIES:
            self._name_cache.popitem(last=False)

    def cache_chat_type(self, chat_id: str, channel_type: str) -> None:
        if not chat_id or not channel_type:
            return
        self._chat_type_cache[chat_id] = channel_type
        self._chat_type_cache.move_to_end(chat_id)
        while len(self._chat_type_cache) > CHAT_TYPE_CACHE_MAX_ENTRIES:
            self._chat_type_cache.popitem(last=False)

    async def resolve_user_name(self, open_id: str) -> str:
        if not open_id:
            return ""
        try:
            safe_id = validate_feishu_id(open_id, "openId")
        except ValueError:
            return open_id
        if safe_id in self._name_cache:
            self._name_cache.move_to_end(safe_id)
            return self._name_cache[safe_id]
        now = time.monotonic()
        neg_exp = self._name_neg_cache.get(safe_id)
        if neg_exp is not None:
            if now < neg_exp:
                return safe_id
            self._name_neg_cache.pop(safe_id, None)
        if self._kv_getter is not None:
            try:
                cached = await self._kv_getter(f"user:{safe_id}")
                if cached:
                    self.cache_user_name(safe_id, cached)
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
                self.cache_user_name(safe_id, name)
                self._name_neg_cache.pop(safe_id, None)
                if self._kv_setter is not None:
                    try:
                        await self._kv_setter(f"user:{safe_id}", name)
                    except Exception:
                        pass
                return name
        except Exception:
            pass
        self._cache_negative_name(safe_id, time.monotonic())
        return safe_id

    async def resolve_chat_channel_type(self, chat_id: str) -> str:
        if not chat_id:
            return "group"
        if chat_id in self._chat_type_cache:
            self._chat_type_cache.move_to_end(chat_id)
            return self._chat_type_cache[chat_id]
        try:
            safe_cid = validate_feishu_id(chat_id, "chatId")
            res = await self.api("GET", f"/open-apis/im/v1/chats/{urllib.parse.quote(safe_cid, safe='')}")
            chat_mode = str((res.get("data") or {}).get("chat_mode") or "")
            ctype = "dm" if chat_mode == "p2p" else "group"
            self.cache_chat_type(chat_id, ctype)
            return ctype
        except Exception:
            return "group"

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

    async def reply_message(
        self,
        message_id: str,
        msg_type: str,
        content: Any,
        *,
        reply_in_thread: bool = False,
    ) -> str:
        safe_mid = validate_feishu_id(message_id, "messageId")
        content_str = content if isinstance(content, str) else json.dumps(content, ensure_ascii=False)
        payload: Dict[str, Any] = {"msg_type": msg_type, "content": content_str}
        if reply_in_thread:
            payload["reply_in_thread"] = True
        res = await self.api(
            "POST",
            f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}/reply",
            payload,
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
        token_override: Optional[str] = None,
    ) -> Tuple[bytes, str]:
        safe_mid = validate_feishu_id(message_id, "messageId")
        safe_key = validate_feishu_id(file_key, "fileKey")
        safe_type = validate_feishu_id(res_type, "resourceType")
        path = (
            f"/open-apis/im/v1/messages/{urllib.parse.quote(safe_mid, safe='')}"
            f"/resources/{urllib.parse.quote(safe_key, safe='')}?type={urllib.parse.quote(safe_type, safe='')}"
        )
        return await self.download_raw_path(path, token_override=token_override, max_bytes=max_bytes)
