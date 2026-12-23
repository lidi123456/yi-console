#!/usr/bin/env python3
"""Official Personal WeChat (ClawBot / iLink Protocol) Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- Interactive `--auth` QR login via iLink `/ilink/bot/get_bot_qrcode` and `/ilink/bot/get_qrcode_status`
- Lightweight `--check-config` credential probe via `/ilink/bot/getupdates`
- Long-polling message ingestion with bounded YCP KV persistence (`get_updates_buf`,
  per-user `context_token` LRU, `seen_msg_ids` dedupe LRU, and pending confirmation tracker)
- Attachment metadata extraction into inbound text & `meta["attachmentsSummary"]` (without CDN decryption)
- Anti-misclick plain-text confirmation loop synced with `interactions/resolve`
- Fail-fast session expiry handling (`errcode == -14` or HTTP 401/403) without hammering iLink
- Embedded standard MCP server `wechat` (`wechat_session_status`, `wechat_send_text`)
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import ipaddress
import json
import os
import queue
import re
import secrets
import socket
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import OrderedDict
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import AuthChannel, OutboxError, YcpConnector  # noqa: E402

DEFAULT_BASE_URL = "https://ilinkai.weixin.qq.com"
ILINK_APP_ID = "bot"
ILINK_APP_CLIENT_VERSION = "132106"
ILINK_AUTH_TYPE = "ilink_bot_token"
ILINK_BOT_TYPE = "3"
ILINK_CHANNEL_VERSION = "2.4.10"
ILINK_SESSION_EXPIRED_ERRCODE = -14
MAX_QR_REFRESH_COUNT = 3

DEFAULT_POLL_TIMEOUT_SEC = 35
MIN_POLL_TIMEOUT_SEC = 5
MAX_POLL_TIMEOUT_SEC = 60

DEFAULT_BARE_APPROVAL_WINDOW_SEC = 300
MIN_BARE_APPROVAL_WINDOW_SEC = 60
MAX_BARE_APPROVAL_WINDOW_SEC = 1800

DEFAULT_AUTH_TOTAL_TIMEOUT_SEC = 300.0
DEFAULT_AUTH_POLL_TIMEOUT_SEC = 38.0
DEFAULT_CHECK_CONFIG_TIMEOUT_SEC = 8.0
DEFAULT_SEND_TIMEOUT_SEC = 15.0
DEFAULT_TYPING_TIMEOUT_SEC = 3.0
TYPING_TICKET_TTL_SEC = 3600.0

MAX_MESSAGE_CHARS = 4000
MAX_HTTP_RESPONSE_BYTES = 4 * 1024 * 1024

# Bounded KV limits: strictly below 32 KiB per key (YCP hard limit is 64 KiB).
MAX_KV_VALUE_BYTES = 28 * 1024
MAX_CONTEXT_TOKENS = 200
MAX_SEEN_MSG_IDS = 500
MAX_PENDING_CONFIRMATIONS = 50
PENDING_CONFIRMATION_TTL_SEC = 3600

KV_UPDATES_BUF = "ilink:get_updates_buf"
KV_CONTEXT_TOKENS = "ilink:context_tokens"
KV_SEEN_MSG_IDS = "ilink:seen_msg_ids"
KV_PENDING_CONFIRMATIONS = "ilink:pending_confirmations"

LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
STANDARD_DECISIONS = frozenset({"allow_once", "allow_always", "reject"})

# Bilingual approval/rejection keywords (Chinese terms use Unicode escapes to keep source ASCII-only).
APPROVE_KEYWORDS = frozenset({
    "approve",
    "approved",
    "agree",
    "yes",
    "y",
    "ok",
    "allow",
    "allow_once",
    "confirm",
    "\u540c\u610f",  # agree
    "\u6279\u51c6",  # approve
    "\u5141\u8bb8",  # allow
    "\u786e\u8ba4",  # confirm
    "\u597d",        # ok
    "\u597d\u7684",  # ok/sure
    "\u662f",        # yes
})
ALWAYS_KEYWORDS = frozenset({
    "always",
    "allow_always",
    "always_allow",
    "\u59cb\u7ec8\u5141\u8bb8",  # always allow
    "\u603b\u662f\u5141\u8bb8",  # always allow
    "\u603b\u662f",              # always
})
REJECT_KEYWORDS = frozenset({
    "reject",
    "rejected",
    "deny",
    "denied",
    "no",
    "n",
    "cancel",
    "refuse",
    "\u62d2\u7edd",              # reject
    "\u53d6\u6d88",              # cancel
    "\u4e0d\u540c\u610f",        # disagree
    "\u4e0d\u5141\u8bb8",        # disallow
    "\u5426",                    # no
})

_URL_QUERY_RE = re.compile(r"((?:wss?|https?)://[^\s'\"<>?#]+)\?[^\s'\"<>#]+", re.IGNORECASE)
_BEARER_RE = re.compile(r"(Bearer\s+)[^\s'\",;]+", re.IGNORECASE)
_CONFIRM_HEAD_RE = re.compile(r"^\s*\[(int_[A-Za-z0-9_-]+)\]")
_OPTIONS_HEADER_RE = re.compile(r"^\s*Options:\s*$", re.IGNORECASE)
_OPTION_LINE_RE = re.compile(r"^\s*(\d+)\.\s+(.+)\s+\(([^()\s]+)\)\s*$")
_EXPLICIT_INTERACTION_RE = re.compile(r"^\s*\[?(int_[A-Za-z0-9_-]+)\]?[\s:]+(.+?)\s*$", re.IGNORECASE)
_BARE_DIGIT_RE = re.compile(r"^[1-9]$")

PROMPT_HINT = """Personal WeChat (ClawBot / iLink) connector.
- Inbound messages are 1:1 direct messages (`channelType: "dm"`, `addressed: true`).
- Outbound replies require an active `context_token` from a recent inbound message by that user.
- Confirmations are delivered as plain-text messages with an `[int_...]` code and numbered options; owners can reply with `int_... 1` (or a bare `1` / `approve` / `reject` when a single confirmation is pending within the approval window).
- Exposes a standard MCP server `wechat` (`wechat_session_status`, `wechat_send_text`).
"""

conn = YcpConnector(
    name="wechat-ilink",
    version="1.0.0",
    capabilities=["inbox", "outbox", "interactions", "mcp"],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="wechat",
    mcp_description="Personal WeChat (ClawBot / iLink) MCP server (session status and text messaging)",
)


# ---------- Security, SSL, Redaction & Config Helpers ----------


def redact_url_query(url: str) -> str:
    """Strip query parameters from a URL before logging or returning errors."""
    parsed = urllib.parse.urlsplit(url)
    if not parsed.query:
        return url
    return urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, parsed.path, "<redacted>", parsed.fragment))


def redact_sensitive_text(text: str, extra_secrets: Optional[List[str]] = None) -> str:
    """Redact URL query strings, Bearer tokens, and explicit secret values from text."""
    out = _URL_QUERY_RE.sub(r"\1?<redacted>", str(text or ""))
    out = _BEARER_RE.sub(r"\1<redacted>", out)
    if extra_secrets:
        for secret in extra_secrets:
            if secret and len(secret) >= 4:
                out = out.replace(secret, "<redacted>")
    return out


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disallow all 3xx HTTP redirects so Bearer tokens and credentials are never leaked."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    def http_error_302(self, req: Any, fp: Any, code: int, msg: str, headers: Any) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def _build_ssl_context() -> ssl.SSLContext:
    """Create a verified TLS context with macOS OpenSSL CA store fallback."""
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


def is_loopback_http_url(url: str) -> bool:
    """Return True if URL uses http:// targeting localhost, 127.0.0.1, or ::1."""
    parsed = urllib.parse.urlparse(url.strip())
    host = (parsed.hostname or "").lower()
    return parsed.scheme.lower() == "http" and host in LOOPBACK_HOSTS


def validate_ilink_base_url(url: str, *, allow_loopback_http: bool = True) -> str:
    """Validate iLink base URL: https:// for remote hosts, optional http:// on loopback only.

    Rejects whitespace, control characters, credentials (`@`), `?`/`#`/`;`, and non-root paths.
    Returns a canonically reconstructed origin (`scheme://host[:port]`).
    """
    if not isinstance(url, str):
        raise ValueError("iLink baseUrl must be a string")
    if any(ord(c) < 0x20 or ord(c) == 0x7F for c in url):
        raise ValueError("iLink baseUrl must not contain control characters")
    raw = url.strip(" ")
    if not raw:
        raise ValueError("iLink baseUrl must not be empty")
    if any(c.isspace() for c in raw):
        raise ValueError("iLink baseUrl must not contain whitespace")
    if any(ch in raw for ch in ("?", "#", ";")):
        raise ValueError(
            f"iLink baseUrl must not include params, query, or fragment: {redact_url_query(raw)!r}"
        )
    parsed = urllib.parse.urlparse(raw)
    scheme = parsed.scheme.lower()
    host = (parsed.hostname or "").lower()
    if not host:
        raise ValueError(f"iLink baseUrl must include a non-empty hostname, got {redact_url_query(raw)!r}")
    if scheme == "https":
        pass
    elif scheme == "http" and allow_loopback_http and host in LOOPBACK_HOSTS:
        pass
    else:
        raise ValueError(
            f"iLink baseUrl must use https:// (or http:// on loopback for local testing), got {redact_url_query(raw)!r}"
        )
    if "@" in parsed.netloc or parsed.username is not None or parsed.password is not None:
        raise ValueError(
            f"iLink baseUrl must not include credentials: {redact_url_query(raw)!r}"
        )
    if parsed.params or parsed.query or parsed.fragment:
        raise ValueError(
            f"iLink baseUrl must not include params, query, or fragment: {redact_url_query(raw)!r}"
        )
    if parsed.netloc.endswith(":"):
        raise ValueError(f"iLink baseUrl has an empty port: {redact_url_query(raw)!r}")
    if parsed.path not in ("", "/"):
        raise ValueError(f"iLink baseUrl must not include a path: {redact_url_query(raw)!r}")
    # Trigger port range validation if specified.
    port = parsed.port
    host_fmt = f"[{host}]" if ":" in host else host
    return f"{scheme}://{host_fmt}" + (f":{port}" if port is not None else "")


_CGNAT_NET = ipaddress.IPv4Network("100.64.0.0/10")
_NAT64_NETS = (
    ipaddress.IPv6Network("64:ff9b::/96"),
    ipaddress.IPv6Network("64:ff9b:1::/48"),
)


def _is_restricted_ip(ip: Any) -> bool:
    if isinstance(ip, ipaddress.IPv6Address):
        if ip.ipv4_mapped is not None:
            return _is_restricted_ip(ip.ipv4_mapped)
        if ip.sixtofour is not None or ip.teredo is not None:
            return True
        if any(ip in net for net in _NAT64_NETS):
            return True
    elif isinstance(ip, ipaddress.IPv4Address):
        if ip in _CGNAT_NET:
            return True
    return bool(
        not ip.is_global
        or ip.is_private
        or ip.is_loopback
        or ip.is_unspecified
        or ip.is_link_local
        or ip.is_multicast
        or ip.is_reserved
    )


def is_restricted_redirect_host(host: str) -> bool:
    """Return True if host is localhost or a non-public IP (loopback, RFC 1918 private, CGNAT, link-local, etc.)."""
    raw = str(host or "").strip().lower()
    if raw.startswith("[") and raw.endswith("]"):
        raw = raw[1:-1]
    if "%" in raw:
        return True
    stripped_dot = raw.rstrip(".")
    if not stripped_dot or stripped_dot == "localhost" or stripped_dot.endswith(".localhost"):
        return True
    try:
        ip = ipaddress.ip_address(stripped_dot)
    except ValueError:
        try:
            ip = ipaddress.IPv4Address(socket.inet_aton(stripped_dot))
        except OSError:
            return False
    return _is_restricted_ip(ip)


def resolve_redirect_base_url(raw_host: str, *, allow_loopback_http: bool = False) -> str:
    """Resolve an iLink `redirect_host` value (bare host[:port] or full URL) into a validated origin."""
    raw = str(raw_host or "").strip()
    if not raw:
        raise ValueError("Empty redirect_host")
    if "://" in raw:
        candidate = raw
    else:
        parsed_probe = urllib.parse.urlparse(f"http://{raw}")
        host = (parsed_probe.hostname or "").lower()
        scheme = "http" if (allow_loopback_http and host in LOOPBACK_HOSTS) else "https"
        candidate = f"{scheme}://{raw}"
    resolved = validate_ilink_base_url(candidate, allow_loopback_http=allow_loopback_http)
    if not allow_loopback_http:
        host = (urllib.parse.urlparse(resolved).hostname or "").lower()
        if is_restricted_redirect_host(host):
            raise ValueError("Refusing loopback or local redirect_host for remote iLink session")
    return resolved


def cfg_str(key: str, env_key: str = "", default: str = "") -> str:
    cfg = conn.config if isinstance(conn.config, dict) else {}
    val = cfg.get(key)
    if isinstance(val, str) and val.strip():
        return val.strip()
    if env_key:
        env_val = os.environ.get(env_key, "").strip()
        if env_val:
            return env_val
    return default.strip()


def cfg_bool(key: str, env_key: str = "", default: bool = True) -> bool:
    cfg = conn.config if isinstance(conn.config, dict) else {}
    val = cfg.get(key)
    if isinstance(val, bool):
        return val
    if isinstance(val, str) and val.strip():
        low = val.strip().lower()
        if low in ("1", "true", "yes", "on"):
            return True
        if low in ("0", "false", "no", "off"):
            return False
    if env_key:
        env_val = os.environ.get(env_key, "").strip().lower()
        if env_val in ("1", "true", "yes", "on"):
            return True
        if env_val in ("0", "false", "no", "off"):
            return False
    return default


def cfg_int_clamped(key: str, default: int, minimum: int, maximum: int, env_key: str = "") -> int:
    cfg = conn.config if isinstance(conn.config, dict) else {}
    raw = cfg.get(key)
    if raw is None and env_key:
        env_val = os.environ.get(env_key, "").strip()
        if env_val:
            raw = env_val
    if raw is None or isinstance(raw, bool):
        return default
    try:
        num = int(raw)
    except (TypeError, ValueError):
        return default
    return max(minimum, min(maximum, num))


def strip_wechat_prefix(user_id: str) -> str:
    val = str(user_id or "").strip()
    if val.lower().startswith("wechat:"):
        return val[7:].strip()
    return val


def chunk_text(text: str, max_chars: int = MAX_MESSAGE_CHARS) -> List[str]:
    """Split long text safely into chunks of at most `max_chars` characters."""
    if len(text) <= max_chars:
        return [text]
    chunks: List[str] = []
    remaining = text
    while len(remaining) > max_chars:
        window = remaining[:max_chars]
        split_at = window.rfind("\n")
        if split_at < max_chars // 2:
            split_at = window.rfind(" ")
        if split_at < max_chars // 2:
            split_at = max_chars
        part = remaining[:split_at]
        if not part:
            part = remaining[:max_chars]
            split_at = max_chars
        chunks.append(part)
        remaining = remaining[split_at:].lstrip("\n") if split_at < max_chars else remaining[split_at:]
    if remaining:
        chunks.append(remaining)
    return chunks


# ---------- iLink Exceptions & HTTP Client ----------


class ILinkHttpError(Exception):
    def __init__(
        self,
        status_code: int,
        message: str,
        *,
        retry_after_sec: Optional[int] = None,
        body: str = "",
    ):
        super().__init__(message)
        self.status_code = status_code
        self.retry_after_sec = retry_after_sec
        self.body = body


class ILinkApiError(Exception):
    def __init__(self, errcode: int, errmsg: str = ""):
        detail = f"WeChat iLink API error (errcode {errcode})"
        if errmsg:
            detail = f"{detail}: {errmsg}"
        super().__init__(detail)
        self.errcode = errcode
        self.errmsg = errmsg


class ILinkSessionExpiredError(ILinkApiError):
    """Raised when iLink reports errcode -14 or HTTP 401/403."""

    def __init__(self, message: str = "WeChat session expired (errcode -14)", *, errcode: int = ILINK_SESSION_EXPIRED_ERRCODE):
        Exception.__init__(self, message)
        self.errcode = errcode
        self.errmsg = message


def generate_wechat_uin() -> str:
    """Generate a fresh random X-WECHAT-UIN header value per authenticated request."""
    return base64.b64encode(str(secrets.randbits(32)).encode("ascii")).decode("ascii")


def _parse_retry_after(headers: Any) -> Optional[int]:
    if not headers:
        return None
    raw = headers.get("Retry-After")
    if not raw:
        return None
    try:
        return max(1, int(str(raw).strip()))
    except ValueError:
        return None


def _is_timeout_error(exc: BaseException) -> bool:
    if isinstance(exc, (TimeoutError, socket.timeout)):
        return True
    if isinstance(exc, urllib.error.URLError):
        reason = getattr(exc, "reason", None)
        if isinstance(reason, (TimeoutError, socket.timeout)):
            return True
        if isinstance(reason, str) and "timed out" in reason.lower():
            return True
    return False


class ILinkClient:
    """Pure-stdlib HTTP client for the Personal WeChat ClawBot / iLink API."""

    def __init__(self) -> None:
        self._typing_tickets: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self._typing_tickets_lock = threading.Lock()

    def clear_typing_tickets(self) -> None:
        with self._typing_tickets_lock:
            self._typing_tickets.clear()

    @property
    def bot_token(self) -> str:
        return cfg_str("botToken", "WECHAT_ILINK_BOT_TOKEN", "")

    @property
    def bot_id(self) -> str:
        return cfg_str("botId", "WECHAT_ILINK_BOT_ID", "")

    @property
    def owner_user_id(self) -> str:
        return cfg_str("ownerUserId", "WECHAT_ILINK_OWNER_USER_ID", "")

    @property
    def sk_route_tag(self) -> str:
        return cfg_str("skRouteTag", "WECHAT_ILINK_SK_ROUTE_TAG", "")

    @property
    def send_typing_enabled(self) -> bool:
        return cfg_bool("sendTyping", "WECHAT_ILINK_SEND_TYPING", default=True)

    @property
    def poll_timeout_sec(self) -> int:
        return cfg_int_clamped(
            "pollTimeoutSec",
            DEFAULT_POLL_TIMEOUT_SEC,
            MIN_POLL_TIMEOUT_SEC,
            MAX_POLL_TIMEOUT_SEC,
            env_key="WECHAT_ILINK_POLL_TIMEOUT_SEC",
        )

    @property
    def bare_approval_window_sec(self) -> int:
        return cfg_int_clamped(
            "bareApprovalWindowSec",
            DEFAULT_BARE_APPROVAL_WINDOW_SEC,
            MIN_BARE_APPROVAL_WINDOW_SEC,
            MAX_BARE_APPROVAL_WINDOW_SEC,
            env_key="WECHAT_ILINK_BARE_APPROVAL_WINDOW_SEC",
        )

    @property
    def base_url(self) -> str:
        raw = cfg_str("baseUrl", "WECHAT_ILINK_BASE_URL", DEFAULT_BASE_URL)
        return validate_ilink_base_url(raw)

    def safe_base_url_for_display(self) -> str:
        try:
            return self.base_url
        except ValueError:
            return "<invalid>"

    def auth_headers(self, token: Optional[str] = None, sk_route_tag: Optional[str] = None) -> Dict[str, str]:
        tok = (token if token is not None else self.bot_token).strip()
        tag = sk_route_tag if sk_route_tag is not None else self.sk_route_tag
        headers = {
            "Content-Type": "application/json",
            "AuthorizationType": ILINK_AUTH_TYPE,
            "X-WECHAT-UIN": generate_wechat_uin(),
            "iLink-App-Id": ILINK_APP_ID,
            "iLink-App-ClientVersion": ILINK_APP_CLIENT_VERSION,
        }
        if tok:
            headers["Authorization"] = f"Bearer {tok}"
        if tag:
            headers["SKRouteTag"] = tag
        return headers

    def qr_headers(self, sk_route_tag: Optional[str] = None) -> Dict[str, str]:
        tag = sk_route_tag if sk_route_tag is not None else self.sk_route_tag
        headers = {
            "iLink-App-Id": ILINK_APP_ID,
            "iLink-App-ClientVersion": ILINK_APP_CLIENT_VERSION,
        }
        if tag:
            headers["SKRouteTag"] = tag
        return headers

    def _http_json_sync(
        self,
        method: str,
        url: str,
        *,
        body: Optional[Dict[str, Any]] = None,
        headers: Optional[Dict[str, str]] = None,
        timeout: float = DEFAULT_SEND_TIMEOUT_SEC,
        secret_to_redact: str = "",
        secrets_to_redact: Optional[List[str]] = None,
    ) -> Dict[str, Any]:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
        req = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
        secrets_list: List[str] = []
        if secret_to_redact:
            secrets_list.append(secret_to_redact)
        if secrets_to_redact:
            secrets_list.extend(s for s in secrets_to_redact if s)
        try:
            with _NO_REDIRECT_OPENER.open(req, timeout=timeout) as resp:
                raw = resp.read(MAX_HTTP_RESPONSE_BYTES + 1)
                if len(raw) > MAX_HTTP_RESPONSE_BYTES:
                    raise ILinkHttpError(502, "WeChat iLink response exceeded maximum allowed size")
                text = raw.decode("utf-8", errors="replace").strip()
                if not text:
                    return {}
                parsed = json.loads(text)
                if not isinstance(parsed, dict):
                    raise ILinkHttpError(502, "WeChat iLink returned a non-object JSON response")
                return parsed
        except urllib.error.HTTPError as exc:
            try:
                err_body = ""
                try:
                    if exc.fp is not None:
                        err_body = exc.read(4096).decode("utf-8", errors="replace")
                except Exception:
                    err_body = ""
                safe_body = redact_sensitive_text(err_body.strip()[:300], secrets_list)
                retry_after = _parse_retry_after(exc.headers)
                if exc.code in (401, 403):
                    raise ILinkSessionExpiredError(
                        f"WeChat authentication rejected (HTTP {exc.code}); please re-scan QR code in Connector settings.",
                        errcode=ILINK_SESSION_EXPIRED_ERRCODE,
                    ) from exc
                detail = f"WeChat iLink HTTP {exc.code}: {safe_body or redact_sensitive_text(str(exc.reason or ''), secrets_list)}"
                raise ILinkHttpError(exc.code, detail, retry_after_sec=retry_after, body=safe_body) from exc
            finally:
                with contextlib.suppress(Exception):
                    exc.close()

    @staticmethod
    def _check_api_error(resp: Dict[str, Any]) -> None:
        raw_errcode = resp.get("errcode")
        raw_ret = resp.get("ret")
        errmsg = str(resp.get("errmsg") or resp.get("msg") or "").strip()

        errcode: Optional[int] = None
        if isinstance(raw_errcode, int) and not isinstance(raw_errcode, bool):
            errcode = raw_errcode
        ret: Optional[int] = None
        if isinstance(raw_ret, int) and not isinstance(raw_ret, bool):
            ret = raw_ret

        if errcode == ILINK_SESSION_EXPIRED_ERRCODE or ret == ILINK_SESSION_EXPIRED_ERRCODE:
            raise ILinkSessionExpiredError(
                "WeChat session expired (errcode -14); please re-scan QR code in Connector settings.",
                errcode=ILINK_SESSION_EXPIRED_ERRCODE,
            )
        if errcode is not None and errcode != 0:
            raise ILinkApiError(errcode, errmsg)
        if ret is not None and ret != 0:
            raise ILinkApiError(ret, errmsg)

    def get_bot_qrcode_sync(
        self,
        *,
        base_url: Optional[str] = None,
        sk_route_tag: Optional[str] = None,
        local_token_list: Optional[List[str]] = None,
        timeout: float = 15.0,
    ) -> Dict[str, Any]:
        burl = base_url or self.base_url
        url = f"{burl}/ilink/bot/get_bot_qrcode?bot_type={ILINK_BOT_TYPE}"
        body = {"local_token_list": list(local_token_list or [])}
        resp = self._http_json_sync(
            "POST",
            url,
            body=body,
            headers=self.auth_headers(token="", sk_route_tag=sk_route_tag),
            timeout=timeout,
            secrets_to_redact=list(local_token_list or []),
        )
        self._check_api_error(resp)
        return resp

    def get_qrcode_status_sync(
        self,
        qrcode: str,
        *,
        base_url: Optional[str] = None,
        sk_route_tag: Optional[str] = None,
        verify_code: Optional[str] = None,
        timeout: float = DEFAULT_AUTH_POLL_TIMEOUT_SEC,
    ) -> Dict[str, Any]:
        burl = base_url or self.base_url
        enc = urllib.parse.quote(qrcode, safe="")
        url = f"{burl}/ilink/bot/get_qrcode_status?qrcode={enc}"
        clean_code = str(verify_code or "").strip()
        if clean_code:
            url += f"&verify_code={urllib.parse.quote(clean_code, safe='')}"
        resp = self._http_json_sync(
            "GET",
            url,
            headers=self.qr_headers(sk_route_tag),
            timeout=timeout,
            secrets_to_redact=[clean_code] if clean_code else None,
        )
        self._check_api_error(resp)
        return resp

    def get_updates_sync(
        self,
        get_updates_buf: str,
        *,
        base_url: Optional[str] = None,
        bot_token: Optional[str] = None,
        sk_route_tag: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> Dict[str, Any]:
        burl = base_url or self.base_url
        tok = bot_token if bot_token is not None else self.bot_token
        eff_timeout = float(timeout if timeout is not None else self.poll_timeout_sec)
        url = f"{burl}/ilink/bot/getupdates"
        payload = {
            "get_updates_buf": get_updates_buf or "",
            "base_info": {"channel_version": ILINK_CHANNEL_VERSION},
        }
        resp = self._http_json_sync(
            "POST",
            url,
            body=payload,
            headers=self.auth_headers(token=tok, sk_route_tag=sk_route_tag),
            timeout=eff_timeout,
            secret_to_redact=tok,
        )
        self._check_api_error(resp)
        return resp

    async def get_updates(self, get_updates_buf: str, *, timeout: Optional[float] = None) -> Dict[str, Any]:
        return await asyncio.to_thread(self.get_updates_sync, get_updates_buf, timeout=timeout)

    def get_typing_ticket_sync(self, to_user_id: str, context_token: str) -> Optional[str]:
        now = time.monotonic()
        with self._typing_tickets_lock:
            cached = self._typing_tickets.get(to_user_id)
            if cached and now < float(cached.get("expires_at") or 0):
                self._typing_tickets.move_to_end(to_user_id)
                ticket = str(cached.get("ticket") or "").strip()
                return ticket or None

        burl = self.base_url
        tok = self.bot_token
        url = f"{burl}/ilink/bot/getconfig"
        payload = {
            "ilink_user_id": to_user_id,
            "context_token": context_token,
            "base_info": {"channel_version": ILINK_CHANNEL_VERSION},
        }
        resp = self._http_json_sync(
            "POST",
            url,
            body=payload,
            headers=self.auth_headers(token=tok),
            timeout=DEFAULT_TYPING_TIMEOUT_SEC,
            secrets_to_redact=[tok, context_token],
        )
        self._check_api_error(resp)
        ticket = str(resp.get("typing_ticket") or "").strip()
        if not ticket:
            return None
        with self._typing_tickets_lock:
            self._typing_tickets.pop(to_user_id, None)
            self._typing_tickets[to_user_id] = {
                "ticket": ticket,
                "expires_at": time.monotonic() + TYPING_TICKET_TTL_SEC,
            }
            while len(self._typing_tickets) > MAX_CONTEXT_TOKENS:
                self._typing_tickets.popitem(last=False)
        return ticket

    def send_typing_sync(self, to_user_id: str, context_token: str) -> None:
        ticket = self.get_typing_ticket_sync(to_user_id, context_token)
        if not ticket:
            return
        burl = self.base_url
        tok = self.bot_token
        url = f"{burl}/ilink/bot/sendtyping"
        payload = {
            "ilink_user_id": to_user_id,
            "typing_ticket": ticket,
            "status": 1,
            "base_info": {"channel_version": ILINK_CHANNEL_VERSION},
        }
        self._http_json_sync(
            "POST",
            url,
            body=payload,
            headers=self.auth_headers(token=tok),
            timeout=DEFAULT_TYPING_TIMEOUT_SEC,
            secrets_to_redact=[tok, context_token, ticket],
        )

    async def send_typing_best_effort(self, to_user_id: str, context_token: str) -> None:
        if not self.send_typing_enabled:
            return
        try:
            await asyncio.to_thread(self.send_typing_sync, to_user_id, context_token)
        except Exception:
            pass

    def send_text_chunk_sync(self, to_user_id: str, text: str, context_token: str) -> str:
        burl = self.base_url
        tok = self.bot_token
        url = f"{burl}/ilink/bot/sendmessage"
        client_id = f"yi_{secrets.token_hex(12)}"
        payload = {
            "msg": {
                "from_user_id": self.bot_id,
                "to_user_id": to_user_id,
                "client_id": client_id,
                "message_type": 2,
                "message_state": 2,
                "context_token": context_token,
                "item_list": [
                    {
                        "type": 1,
                        "text_item": {"text": text},
                    }
                ],
            },
            "base_info": {"channel_version": ILINK_CHANNEL_VERSION},
        }
        resp = self._http_json_sync(
            "POST",
            url,
            body=payload,
            headers=self.auth_headers(token=tok),
            timeout=DEFAULT_SEND_TIMEOUT_SEC,
            secrets_to_redact=[tok, context_token],
        )
        self._check_api_error(resp)
        return str(resp.get("message_id") or resp.get("msg_id") or client_id)

    async def send_text(self, to_user_id: str, text: str, context_token: str) -> Tuple[str, int]:
        await self.send_typing_best_effort(to_user_id, context_token)
        chunks = chunk_text(text, MAX_MESSAGE_CHARS)
        last_id = ""
        for part in chunks:
            last_id = await asyncio.to_thread(self.send_text_chunk_sync, to_user_id, part, context_token)
        return last_id, len(chunks)


client = ILinkClient()


# ---------- Bounded State & YCP KV Persistence ----------


def _serialize_lru_dict(
    od: "OrderedDict[str, Any]",
    *,
    max_entries: int,
    max_bytes: int = MAX_KV_VALUE_BYTES,
) -> str:
    """Enforce entry count and UTF-8 byte budget by evicting oldest entries."""
    while len(od) > max_entries:
        od.popitem(last=False)
    raw = json.dumps(od, ensure_ascii=False, separators=(",", ":"))
    while len(raw.encode("utf-8")) > max_bytes and od:
        od.popitem(last=False)
        raw = json.dumps(od, ensure_ascii=False, separators=(",", ":"))
    return raw


def _serialize_lru_id_list(
    od: "OrderedDict[str, int]",
    *,
    max_entries: int,
    max_bytes: int = MAX_KV_VALUE_BYTES,
) -> str:
    """Serialize LRU ID keys as a compact JSON array under `max_bytes`."""
    while len(od) > max_entries:
        od.popitem(last=False)
    raw = json.dumps(list(od.keys()), ensure_ascii=False, separators=(",", ":"))
    while len(raw.encode("utf-8")) > max_bytes and od:
        od.popitem(last=False)
        raw = json.dumps(list(od.keys()), ensure_ascii=False, separators=(",", ":"))
    return raw


class WeChatState:
    """In-memory state mirrored into bounded YCP KV entries (< 32 KiB each)."""

    def __init__(self, time_fn: Callable[[], float] = time.time):
        self._time = time_fn
        self.updates_buf: str = ""
        self.context_tokens: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self.seen_msg_ids: "OrderedDict[str, int]" = OrderedDict()
        self.pending_confirmations: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self.session_expired: bool = False
        self.kv_loaded: bool = False
        self._load_lock: Optional[asyncio.Lock] = None
        self._load_lock_loop: Optional[asyncio.AbstractEventLoop] = None

    def reset(self) -> None:
        self.updates_buf = ""
        self.context_tokens.clear()
        self.seen_msg_ids.clear()
        self.pending_confirmations.clear()
        self.session_expired = False
        self.kv_loaded = False
        self._load_lock = None
        self._load_lock_loop = None

    def _get_load_lock(self) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._load_lock is None or self._load_lock_loop is not loop:
            self._load_lock = asyncio.Lock()
            self._load_lock_loop = loop
        return self._load_lock

    async def load_from_kv(self) -> None:
        if self.kv_loaded:
            return
        async with self._get_load_lock():
            if self.kv_loaded:
                return
            # Propagate transient kv_get failures WITHOUT marking kv_loaded = True so subsequent
            # operations retry loading instead of overwriting persisted KV state with empty dicts.
            buf = await conn.kv_get(KV_UPDATES_BUF)
            raw_ct = await conn.kv_get(KV_CONTEXT_TOKENS)
            raw_seen = await conn.kv_get(KV_SEEN_MSG_IDS)
            raw_pending = await conn.kv_get(KV_PENDING_CONFIRMATIONS)

            if isinstance(buf, str) and buf and not self.updates_buf:
                self.updates_buf = buf
            if raw_ct:
                try:
                    parsed = json.loads(raw_ct)
                except (ValueError, TypeError):
                    parsed = None
                if isinstance(parsed, dict):
                    merged_ct: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
                    for uid, entry in parsed.items():
                        if isinstance(uid, str) and isinstance(entry, dict) and isinstance(entry.get("token"), str):
                            tok = entry["token"].strip()
                            if tok:
                                updated = int(entry.get("updated_at") or 0)
                                merged_ct[uid] = {"token": tok, "updated_at": updated}
                    for uid, mem_entry in self.context_tokens.items():
                        kv_entry = merged_ct.get(uid)
                        if kv_entry is None or int(mem_entry.get("updated_at") or 0) >= int(kv_entry.get("updated_at") or 0):
                            merged_ct.pop(uid, None)
                            merged_ct[uid] = mem_entry
                    while len(merged_ct) > MAX_CONTEXT_TOKENS:
                        merged_ct.popitem(last=False)
                    self.context_tokens = merged_ct
            if raw_seen:
                try:
                    parsed = json.loads(raw_seen)
                except (ValueError, TypeError):
                    parsed = None
                now_i = int(self._time())
                if isinstance(parsed, list):
                    merged_seen: "OrderedDict[str, int]" = OrderedDict()
                    for mid in parsed:
                        if isinstance(mid, str) and mid:
                            merged_seen[mid] = now_i
                    for mid, ts_val in self.seen_msg_ids.items():
                        merged_seen.pop(mid, None)
                        merged_seen[mid] = ts_val
                    while len(merged_seen) > MAX_SEEN_MSG_IDS:
                        merged_seen.popitem(last=False)
                    self.seen_msg_ids = merged_seen
            if raw_pending:
                try:
                    parsed = json.loads(raw_pending)
                except (ValueError, TypeError):
                    parsed = None
                if isinstance(parsed, dict):
                    merged_pending: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
                    for iid, entry in parsed.items():
                        if isinstance(iid, str) and isinstance(entry, dict) and entry.get("interactionId"):
                            merged_pending[iid] = entry
                    for iid, mem_entry in self.pending_confirmations.items():
                        kv_entry = merged_pending.get(iid)
                        if kv_entry is None or float(mem_entry.get("createdAt") or 0) >= float(kv_entry.get("createdAt") or 0):
                            merged_pending.pop(iid, None)
                            merged_pending[iid] = mem_entry
                    self.pending_confirmations = merged_pending
                    self.prune_pending_confirmations()
            self.kv_loaded = True

    async def save_updates_buf(self, buf: str) -> None:
        self.updates_buf = buf
        if len(buf.encode("utf-8")) > MAX_KV_VALUE_BYTES:
            return
        try:
            await conn.kv_set(KV_UPDATES_BUF, buf)
        except Exception:
            pass

    def get_context_token(self, user_id: str) -> Optional[str]:
        entry = self.context_tokens.get(user_id)
        if not entry:
            return None
        tok = str(entry.get("token") or "").strip()
        return tok or None

    async def record_context_token(self, user_id: str, token: str) -> str:
        uid = strip_wechat_prefix(user_id)
        tok = str(token or "").strip()
        if not uid or not tok:
            return ""
        self.context_tokens.pop(uid, None)
        self.context_tokens[uid] = {"token": tok, "updated_at": int(self._time())}
        serialized = _serialize_lru_dict(self.context_tokens, max_entries=MAX_CONTEXT_TOKENS)
        try:
            await conn.kv_set(KV_CONTEXT_TOKENS, serialized)
        except Exception:
            pass
        return serialized

    def is_seen(self, msg_id: str) -> bool:
        return msg_id in self.seen_msg_ids

    async def mark_seen(self, msg_id: str) -> str:
        self.seen_msg_ids.pop(msg_id, None)
        self.seen_msg_ids[msg_id] = int(self._time())
        serialized = _serialize_lru_id_list(self.seen_msg_ids, max_entries=MAX_SEEN_MSG_IDS)
        try:
            await conn.kv_set(KV_SEEN_MSG_IDS, serialized)
        except Exception:
            pass
        return serialized

    def prune_pending_confirmations(self, now: Optional[float] = None) -> bool:
        ts = self._time() if now is None else now
        removed = False
        stale = [
            iid
            for iid, entry in self.pending_confirmations.items()
            if ts - float(entry.get("createdAt") or 0) > PENDING_CONFIRMATION_TTL_SEC
        ]
        for iid in stale:
            self.pending_confirmations.pop(iid, None)
            removed = True
        while len(self.pending_confirmations) > MAX_PENDING_CONFIRMATIONS:
            self.pending_confirmations.popitem(last=False)
            removed = True
        return removed

    async def save_pending_confirmations(self) -> str:
        self.prune_pending_confirmations()
        serialized = _serialize_lru_dict(self.pending_confirmations, max_entries=MAX_PENDING_CONFIRMATIONS)
        try:
            await conn.kv_set(KV_PENDING_CONFIRMATIONS, serialized)
        except Exception:
            pass
        return serialized

    async def add_pending_confirmation(self, entry: Dict[str, Any]) -> str:
        iid = str(entry.get("interactionId") or "").strip()
        if not iid:
            return "{}"
        self.pending_confirmations.pop(iid, None)
        self.pending_confirmations[iid] = entry
        return await self.save_pending_confirmations()

    async def remove_pending_confirmation(self, interaction_id: str) -> bool:
        key = self.find_pending_key(interaction_id)
        if not key:
            return False
        self.pending_confirmations.pop(key, None)
        await self.save_pending_confirmations()
        return True

    def find_pending_key(self, interaction_id: str) -> Optional[str]:
        if interaction_id in self.pending_confirmations:
            return interaction_id
        low = interaction_id.lower()
        for k in self.pending_confirmations:
            if k.lower() == low:
                return k
        return None

    def get_pending_confirmation(self, interaction_id: str) -> Optional[Dict[str, Any]]:
        self.prune_pending_confirmations()
        key = self.find_pending_key(interaction_id)
        return self.pending_confirmations.get(key) if key else None

    def recent_pending_for_user(self, user_id: str, window_sec: int, now: Optional[float] = None) -> List[Dict[str, Any]]:
        ts = self._time() if now is None else now
        self.prune_pending_confirmations(now=ts)
        uid = strip_wechat_prefix(user_id)
        matches: List[Dict[str, Any]] = []
        for entry in self.pending_confirmations.values():
            if strip_wechat_prefix(str(entry.get("targetUserId") or "")) != uid:
                continue
            age = ts - float(entry.get("createdAt") or 0)
            if age <= window_sec:
                matches.append(entry)
        return matches

    def active_pending_confirmations(self, now: Optional[float] = None) -> List[Dict[str, Any]]:
        self.prune_pending_confirmations(now=now)
        return list(self.pending_confirmations.values())


state = WeChatState()


# ---------- Inbound Parsing & Plain-Text Approval Matching ----------


def _safe_int(value: Any) -> Optional[int]:
    if isinstance(value, bool) or value is None:
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def parse_ilink_item_list(item_list: Any) -> Tuple[str, List[Dict[str, Any]], bool]:
    """Extract clean message text and attachment metadata summaries from iLink `item_list`.

    Returns `(combined_text, attachments_summary, has_non_text_or_quote)`.
    """
    if not isinstance(item_list, list):
        return "", [], False
    text_parts: List[str] = []
    attachments_summary: List[Dict[str, Any]] = []
    has_non_text_or_quote = False

    for item in item_list:
        if not isinstance(item, dict):
            continue
        itype = _safe_int(item.get("type"))
        if itype == 1:
            t_item = item.get("text_item") if isinstance(item.get("text_item"), dict) else {}
            txt = str(t_item.get("text") or "").strip()
            ref_msg = item.get("ref_msg") if isinstance(item.get("ref_msg"), dict) else None
            if ref_msg:
                has_non_text_or_quote = True
                ref_title = str(ref_msg.get("title") or "").strip()
                ref_mi = ref_msg.get("message_item") if isinstance(ref_msg.get("message_item"), dict) else {}
                ref_ti = ref_mi.get("text_item") if isinstance(ref_mi.get("text_item"), dict) else {}
                ref_txt = str(ref_ti.get("text") or ref_title or "").strip()
                if ref_txt:
                    snippet = ref_txt[:160] + ("..." if len(ref_txt) > 160 else "")
                    text_parts.append(f"[Quoted: {snippet}]")
            if txt:
                text_parts.append(txt)
        elif itype == 2:
            has_non_text_or_quote = True
            img = item.get("image_item") if isinstance(item.get("image_item"), dict) else {}
            entry: Dict[str, Any] = {"type": "image"}
            size = _safe_int(img.get("hd_size") or img.get("mid_size") or img.get("thumb_size"))
            if size is not None and size > 0:
                entry["sizeBytes"] = size
            w = _safe_int(img.get("thumb_width") or img.get("width"))
            h = _safe_int(img.get("thumb_height") or img.get("height"))
            if w and h:
                entry["width"] = w
                entry["height"] = h
            attachments_summary.append(entry)
            text_parts.append("[Image attachment]")
        elif itype == 3:
            has_non_text_or_quote = True
            voice = item.get("voice_item") if isinstance(item.get("voice_item"), dict) else {}
            entry = {"type": "voice"}
            playtime = _safe_int(voice.get("playtime"))
            if playtime is not None and playtime > 0:
                entry["durationMs"] = playtime
            transcript = str(voice.get("text") or "").strip()
            if transcript:
                entry["transcript"] = transcript[:500]
                text_parts.append(f"[Voice attachment: {transcript}]")
            else:
                text_parts.append("[Voice attachment]")
            attachments_summary.append(entry)
        elif itype == 4:
            has_non_text_or_quote = True
            fitem = item.get("file_item") if isinstance(item.get("file_item"), dict) else {}
            fname = str(fitem.get("file_name") or fitem.get("name") or "").strip()
            entry = {"type": "file"}
            if fname:
                entry["name"] = fname[:200]
            fsize = _safe_int(fitem.get("len") or fitem.get("size") or fitem.get("file_size"))
            if fsize is not None and fsize > 0:
                entry["sizeBytes"] = fsize
            attachments_summary.append(entry)
            text_parts.append(f"[File attachment: {fname}]" if fname else "[File attachment]")
        elif itype == 5:
            has_non_text_or_quote = True
            vitem = item.get("video_item") if isinstance(item.get("video_item"), dict) else {}
            entry = {"type": "video"}
            vsize = _safe_int(vitem.get("video_size") or vitem.get("size"))
            if vsize is not None and vsize > 0:
                entry["sizeBytes"] = vsize
            play_len = _safe_int(vitem.get("play_length") or vitem.get("duration"))
            if play_len is not None and play_len > 0:
                entry["durationSec"] = play_len
            attachments_summary.append(entry)
            text_parts.append("[Video attachment]")
        elif itype is not None:
            has_non_text_or_quote = True
            attachments_summary.append({"type": f"unknown_{itype}"})
            text_parts.append(f"[Attachment (type {itype})]")

    return "\n".join(p for p in text_parts if p).strip(), attachments_summary, has_non_text_or_quote


def extract_message_id(msg: Dict[str, Any]) -> str:
    """Derive a stable deduplication ID for an inbound iLink message."""
    for key in ("msg_id", "message_id", "client_id", "seq"):
        val = msg.get(key)
        if val is None or isinstance(val, bool) or val == 0:
            continue
        text_val = str(val).strip()
        if not text_val or text_val == "0":
            continue
        return text_val
    digest_src = json.dumps(
        {
            "from": msg.get("from_user_id"),
            "ts": msg.get("create_time_ms"),
            "items": msg.get("item_list"),
        },
        sort_keys=True,
        ensure_ascii=False,
    ).encode("utf-8")
    return "wx_" + hashlib.sha256(digest_src).hexdigest()[:24]


def parse_confirmation_outbox(
    env: Dict[str, Any],
    target_user_id: str,
    now: Optional[float] = None,
) -> Optional[Dict[str, Any]]:
    """Detect and parse a delivered confirmation card (plain-text fallback or raw interaction)."""
    ts = state._time() if now is None else now
    action = str(env.get("action") or "").strip().lower()
    payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
    bot = env.get("bot") if isinstance(env.get("bot"), dict) else {}
    bot_id = str(bot.get("id") or "").strip()
    meta = payload.get("meta") if isinstance(payload.get("meta"), dict) else {}
    raw_inter = payload.get("interaction") if isinstance(payload.get("interaction"), dict) else None
    meta_iid = str(meta.get("interactionId") or "").strip()
    if action not in ("confirm", "notify") and raw_inter is None and not meta_iid:
        return None
    text = str(payload.get("text") or "")

    interaction_id = ""
    options: List[Dict[str, Any]] = []

    if raw_inter:
        interaction_id = str(raw_inter.get("interactionId") or "").strip()
        raw_opts = raw_inter.get("options") if isinstance(raw_inter.get("options"), list) else []
        for idx, opt in enumerate(raw_opts[:20], start=1):
            if not isinstance(opt, dict):
                continue
            oid = str(opt.get("id") or "").strip()
            label = str(opt.get("label") or oid).strip()[:120]
            if oid:
                options.append({"index": idx, "id": oid, "label": label})

    if not interaction_id and meta_iid:
        interaction_id = meta_iid

    head_match = _CONFIRM_HEAD_RE.match(text)
    if not interaction_id and head_match:
        interaction_id = head_match.group(1).strip()

    if not interaction_id:
        return None

    # Parse numbered options from the last `Options:` section in plain-text fallback.
    if not options and text:
        lines = text.splitlines()
        opt_header_idx = -1
        for i, line in enumerate(lines):
            if _OPTIONS_HEADER_RE.match(line):
                opt_header_idx = i
        if opt_header_idx >= 0:
            for line in lines[opt_header_idx + 1 :]:
                m = _OPTION_LINE_RE.match(line)
                if not m:
                    if line.strip():
                        break
                    continue
                idx_num = int(m.group(1))
                label = m.group(2).strip()[:120]
                oid = m.group(3).strip()[:80]
                if oid:
                    options.append({"index": idx_num, "id": oid, "label": label})
                if len(options) >= 20:
                    break

    return {
        "interactionId": interaction_id,
        "botId": bot_id,
        "targetUserId": strip_wechat_prefix(target_user_id),
        "options": options,
        "createdAt": float(ts),
    }


def _keyword_to_decision(token: str) -> Optional[str]:
    low = token.strip().lower()
    if low in APPROVE_KEYWORDS:
        return "allow_once"
    if low in ALWAYS_KEYWORDS:
        return "allow_always"
    if low in REJECT_KEYWORDS:
        return "reject"
    return None


def map_choice_to_decision(
    choice_raw: str,
    pending: Optional[Dict[str, Any]],
) -> Optional[Tuple[str, Optional[str], str]]:
    """Map a user choice (index, keyword, or option ID) to `(decision, option_id, display_label)`.

    Follows `crates/bots/src/engine/interactions.rs`:
    - Standard options (`allow_once`, `allow_always`, `reject`) pass `decision=<id>`, `option_id=None`.
    - Custom options pass `decision="option"`, `option_id=<id>`.
    """
    choice = choice_raw.strip()
    if not choice:
        return None
    options = pending.get("options") if (isinstance(pending, dict) and isinstance(pending.get("options"), list)) else []

    # 1. Numeric option index (1-based)
    if choice.isdigit():
        idx = int(choice)
        if idx < 1:
            return None
        for opt in options:
            if not isinstance(opt, dict):
                continue
            if _safe_int(opt.get("index")) == idx:
                oid = str(opt.get("id") or "").strip()
                label = str(opt.get("label") or oid).strip()
                if not oid:
                    return None
                if oid in STANDARD_DECISIONS:
                    return oid, None, label
                return "option", oid, label
        return None

    # 2. Exact match against option ID or label in pending options
    low = choice.lower()
    for opt in options:
        if not isinstance(opt, dict):
            continue
        oid = str(opt.get("id") or "").strip()
        label = str(opt.get("label") or oid).strip()
        if oid and (oid.lower() == low or label.lower() == low):
            if oid in STANDARD_DECISIONS:
                return oid, None, label
            return "option", oid, label

    # 3. Standard bilingual keywords (only fall back unconditionally when card declared no options)
    kw_decision = _keyword_to_decision(choice)
    if kw_decision:
        if not options:
            return kw_decision, None, kw_decision
        for opt in options:
            if isinstance(opt, dict) and str(opt.get("id") or "").strip() == kw_decision:
                return kw_decision, None, str(opt.get("label") or kw_decision)
        return None

    return None


def _sender_role_for(user_id: str) -> str:
    owner_id = strip_wechat_prefix(client.owner_user_id)
    uid = strip_wechat_prefix(user_id)
    return "owner" if (owner_id and owner_id == uid) else "user"


def _default_single_bot_id() -> str:
    enabled = [
        b
        for b in (conn.bindings or [])
        if isinstance(b, dict)
        and b.get("enabled", True)
        and b.get("botId")
        and ("interactions:resolve" in (b.get("scopes") or []) or not b.get("scopes"))
    ]
    if len(enabled) == 1:
        return str(enabled[0]["botId"])
    return ""


async def _send_reply_best_effort(to_user_id: str, text: str) -> None:
    ctx_tok = state.get_context_token(to_user_id)
    if not ctx_tok:
        return
    try:
        await client.send_text(to_user_id, text, ctx_tok)
    except Exception as exc:
        safe = redact_sensitive_text(str(exc), [client.bot_token, ctx_tok])
        sys.stderr.write(f"[wechat-ilink] failed to send approval reply: {safe}\n")
        sys.stderr.flush()


async def try_handle_approval_reply(
    from_user_id: str,
    text: str,
    *,
    has_non_text_or_quote: bool = False,
    now: Optional[float] = None,
) -> bool:
    """Attempt to resolve a pending interaction from plain-text WeChat input.

    Returns True if intercepted (must NOT be forwarded to `inbox/push`), False otherwise.
    """
    stripped = text.strip()
    if not stripped:
        return False

    # Case A: Explicit interaction code prefix (e.g. `int_abc123 1`, `[int_abc123] approve`, `int_abc123 opt_a`).
    explicit_match = _EXPLICIT_INTERACTION_RE.match(stripped)
    if explicit_match:
        raw_iid = explicit_match.group(1).strip()
        choice_raw = explicit_match.group(2).strip()
        pending = state.get_pending_confirmation(raw_iid)
        iid = str(pending["interactionId"]) if pending else raw_iid
        bot_id = str(pending.get("botId") or "").strip() if pending else _default_single_bot_id()

        mapped = map_choice_to_decision(choice_raw, pending)
        if mapped is None:
            if pending is None:
                await _send_reply_best_effort(
                    from_user_id,
                    f"Confirmation {iid} is already handled or expired.",
                )
            else:
                await _send_reply_best_effort(
                    from_user_id,
                    f"Invalid option '{choice_raw}' for confirmation {iid}.",
                )
            return True

        if not bot_id:
            await _send_reply_best_effort(
                from_user_id,
                f"Confirmation {iid} is already handled or expired.",
            )
            return True

        decision, option_id, label = mapped
        actor_role = _sender_role_for(from_user_id)
        try:
            res = await conn.resolve_interaction(
                interaction_id=iid,
                bot_id=bot_id,
                decision=decision,
                option_id=option_id,
                actor_id=from_user_id,
                actor_name=from_user_id,
                actor_role=actor_role,
            )
        except Exception as exc:
            safe = redact_sensitive_text(str(exc), [client.bot_token])
            await _send_reply_best_effort(
                from_user_id,
                f"Failed to resolve confirmation {iid}: {safe[:160]}",
            )
            return True

        status = str((res or {}).get("status") or "").strip().lower()
        if status == "resolved":
            await state.remove_pending_confirmation(iid)
            await _send_reply_best_effort(from_user_id, f"Confirmed [{iid}]: {label}.")
            return True
        if status == "expired":
            await state.remove_pending_confirmation(iid)
            await _send_reply_best_effort(from_user_id, f"Confirmation {iid} has expired.")
            return True
        if status in ("already_handled", "not_found"):
            await state.remove_pending_confirmation(iid)
            await _send_reply_best_effort(from_user_id, f"Confirmation {iid} is already handled or expired.")
            return True
        if status == "forbidden":
            await _send_reply_best_effort(from_user_id, f"You are not authorized to resolve confirmation {iid}.")
            return True

        await _send_reply_best_effort(from_user_id, f"Confirmation {iid} could not be resolved (status: {status or 'unknown'}).")
        return True

    # Case B: Bare reply (exact single digit 1..9 or exact bilingual approval/rejection keyword).
    if has_non_text_or_quote:
        return False

    is_bare_digit = bool(_BARE_DIGIT_RE.fullmatch(stripped))
    is_bare_keyword = _keyword_to_decision(stripped) is not None
    if not (is_bare_digit or is_bare_keyword):
        return False

    window_sec = client.bare_approval_window_sec
    recent = state.recent_pending_for_user(from_user_id, window_sec, now=now)
    if len(recent) != 1:
        # 0 pending, >1 pending, or outside window -> never intercept.
        return False

    pending = recent[0]
    iid = str(pending.get("interactionId") or "").strip()
    bot_id = str(pending.get("botId") or "").strip() or _default_single_bot_id()
    if not iid or not bot_id:
        return False

    mapped = map_choice_to_decision(stripped, pending)
    if mapped is None:
        # Out-of-range digit for this confirmation -> pass through as regular chat.
        return False

    decision, option_id, label = mapped
    actor_role = _sender_role_for(from_user_id)
    try:
        res = await conn.resolve_interaction(
            interaction_id=iid,
            bot_id=bot_id,
            decision=decision,
            option_id=option_id,
            actor_id=from_user_id,
            actor_name=from_user_id,
            actor_role=actor_role,
        )
    except Exception as exc:
        safe = redact_sensitive_text(str(exc), [client.bot_token])
        sys.stderr.write(f"[wechat-ilink] bare approval resolve error for {iid}: {safe}\n")
        sys.stderr.flush()
        return False

    status = str((res or {}).get("status") or "").strip().lower()
    if status == "resolved":
        await state.remove_pending_confirmation(iid)
        await _send_reply_best_effort(from_user_id, f"Confirmed [{iid}]: {label}.")
        return True

    if status in ("already_handled", "expired", "not_found"):
        # Already handled in Desktop App or expired -> evict stale cache and pass message to inbox/push.
        await state.remove_pending_confirmation(iid)
        return False

    # Forbidden or unexpected -> do not swallow a bare message from an unprivileged sender.
    return False


async def handle_inbound_message(msg: Dict[str, Any], *, now: Optional[float] = None) -> bool:
    """Process one inbound iLink message. Returns True if pushed to inbox or handled as approval."""
    if not isinstance(msg, dict):
        return False

    # Skip bot's own outbound echoes.
    msg_type = _safe_int(msg.get("message_type"))
    if msg_type == 2:
        return False

    from_user_id = strip_wechat_prefix(str(msg.get("from_user_id") or ""))
    if not from_user_id:
        return False
    if client.bot_id and from_user_id == client.bot_id:
        return False

    # Always persist latest context_token immediately so outbound replies work.
    context_token = str(msg.get("context_token") or "").strip()
    if context_token:
        await state.record_context_token(from_user_id, context_token)

    event_id = extract_message_id(msg)
    if state.is_seen(event_id):
        return False

    text, attachments_summary, has_non_text_or_quote = parse_ilink_item_list(msg.get("item_list"))
    if not text:
        await state.mark_seen(event_id)
        return False

    # Check anti-misclick plain-text approval loop before forwarding to Bot inbox.
    if await try_handle_approval_reply(
        from_user_id,
        text,
        has_non_text_or_quote=has_non_text_or_quote,
        now=now,
    ):
        await state.mark_seen(event_id)
        return True

    to_user_id = str(msg.get("to_user_id") or "").strip()
    client_id = str(msg.get("client_id") or "").strip()
    occurred_at = _safe_int(msg.get("create_time_ms"))
    if occurred_at is None or occurred_at <= 0:
        occurred_at = int(state._time() * 1000)

    sender_role = _sender_role_for(from_user_id)

    meta: Dict[str, Any] = {
        "platform": "wechat-ilink",
        "fromUserId": from_user_id,
    }
    if to_user_id:
        meta["toUserId"] = to_user_id
    if client_id:
        meta["clientId"] = client_id
    if attachments_summary:
        meta["attachmentsSummary"] = attachments_summary

    await conn.push_event(
        event_id=event_id,
        text=text,
        thread_id=f"wechat:{from_user_id}",
        channel_id=from_user_id,
        channel_type="dm",
        sender_id=from_user_id,
        sender_name=from_user_id,
        sender_role=sender_role,
        is_thread_scoped=False,
        addressed=True,
        occurred_at=occurred_at,
        meta=meta,
    )
    await state.mark_seen(event_id)
    return True


# ---------- Outbound Delivery (`on_outbox`) ----------


def _format_interaction_fallback_text(inter: Dict[str, Any]) -> str:
    iid = str(inter.get("interactionId") or "").strip()
    title = str(inter.get("title") or "").strip()
    summary = str(inter.get("summary") or "").strip()
    text = f"[{iid}] {title}\n{summary}".strip() if iid else f"{title}\n{summary}".strip()
    opts = inter.get("options") if isinstance(inter.get("options"), list) else []
    if opts:
        lines = [text, "Options:"]
        for idx, opt in enumerate(opts, start=1):
            if not isinstance(opt, dict):
                continue
            oid = str(opt.get("id") or "").strip()
            label = str(opt.get("label") or oid).strip()
            if oid:
                lines.append(f"  {idx}. {label} ({oid})")
        text = "\n".join(lines)
    return text


def _resolve_outbox_recipient(env: Dict[str, Any]) -> str:
    target = env.get("target") if isinstance(env.get("target"), dict) else {}
    binding_meta = env.get("bindingMeta") if isinstance(env.get("bindingMeta"), dict) else {}
    for candidate in (
        target.get("channelId"),
        target.get("threadId"),
        binding_meta.get("defaultUserId"),
        binding_meta.get("ownerUserId"),
        client.owner_user_id,
    ):
        uid = strip_wechat_prefix(str(candidate or ""))
        if uid:
            return uid
    return ""


async def _report_session_expired(detail: str) -> None:
    state.session_expired = True
    try:
        await conn.report_status("error", detail)
    except Exception:
        pass


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> Optional[str]:
    action = str(env.get("action") or "reply").strip().lower()
    if action in ("update", "react"):
        return None

    if state.session_expired:
        raise OutboxError(
            "WeChat session expired (errcode -14); please re-scan QR code in Connector settings.",
            disposition="permanent",
        )

    if not state.kv_loaded:
        try:
            await state.load_from_kv()
        except Exception as exc:
            safe = redact_sensitive_text(str(exc), [client.bot_token])
            raise OutboxError(f"Failed to load WeChat KV state: {safe}", disposition="retryable") from exc

    to_user_id = _resolve_outbox_recipient(env)
    if not to_user_id:
        raise OutboxError(
            "No target WeChat user ID provided and ownerUserId is not configured.",
            disposition="permanent",
        )

    context_token = state.get_context_token(to_user_id)
    if not context_token:
        raise OutboxError(
            "No active WeChat context_token for user; ask the user to send a WeChat message to the bot first.",
            disposition="permanent",
        )

    payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
    text = str(payload.get("text") or "").strip()
    raw_inter = payload.get("interaction") if isinstance(payload.get("interaction"), dict) else None
    if raw_inter and (not text or not _CONFIRM_HEAD_RE.match(text)):
        text = _format_interaction_fallback_text(raw_inter)
    if not text:
        raise OutboxError("Outbound WeChat message text is empty.", disposition="permanent")

    pending_card = parse_confirmation_outbox(env, to_user_id)
    secrets_list = [client.bot_token, context_token]

    try:
        ext_id, _chunks = await client.send_text(to_user_id, text, context_token)
    except ILinkSessionExpiredError as exc:
        msg = "WeChat session expired (errcode -14); please re-scan QR code in Connector settings."
        await _report_session_expired(msg)
        raise OutboxError(redact_sensitive_text(str(exc), secrets_list), disposition="permanent") from exc
    except ILinkHttpError as exc:
        safe = redact_sensitive_text(str(exc), secrets_list)
        if exc.status_code in (401, 403):
            msg = "WeChat session expired (errcode -14); please re-scan QR code in Connector settings."
            await _report_session_expired(msg)
            raise OutboxError(safe, disposition="permanent") from exc
        if exc.status_code == 429:
            raise OutboxError(
                safe,
                disposition="retryable",
                retry_after_sec=exc.retry_after_sec or 5,
            ) from exc
        if exc.status_code >= 500:
            raise OutboxError(safe, disposition="retryable") from exc
        raise OutboxError(safe, disposition="permanent") from exc
    except ILinkApiError as exc:
        safe = redact_sensitive_text(str(exc), secrets_list)
        if exc.errcode == ILINK_SESSION_EXPIRED_ERRCODE:
            msg = "WeChat session expired (errcode -14); please re-scan QR code in Connector settings."
            await _report_session_expired(msg)
            raise OutboxError(safe, disposition="permanent") from exc
        raise OutboxError(safe, disposition="retryable") from exc
    except (urllib.error.URLError, TimeoutError, socket.timeout, OSError) as exc:
        safe = redact_sensitive_text(str(exc), secrets_list)
        raise OutboxError(f"WeChat network error: {safe}", disposition="retryable") from exc

    if pending_card is not None:
        await state.add_pending_confirmation(pending_card)

    return ext_id


# ---------- Embedded Standard MCP Server (`wechat`) ----------


@conn.mcp_tool(
    "wechat_session_status",
    "Return Personal WeChat (iLink) connection status, bot/owner identifiers, and users with cached reply context timestamps (never exposes tokens).",
    domain="session",
    read_only=True,
    destructive=False,
    input_schema={"type": "object", "properties": {}},
)
async def mcp_wechat_session_status(_args: Dict[str, Any]) -> Dict[str, Any]:
    if not state.kv_loaded:
        await state.load_from_kv()
    active_users = [
        {
            "userId": uid,
            "updatedAt": int(entry.get("updated_at") or 0),
        }
        for uid, entry in state.context_tokens.items()
    ]
    return {
        "connected": bool(client.bot_token) and not state.session_expired,
        "sessionExpired": state.session_expired,
        "botId": client.bot_id,
        "ownerUserId": client.owner_user_id,
        "baseUrl": client.safe_base_url_for_display(),
        "activeUsers": active_users,
        "pendingConfirmationCount": len(state.active_pending_confirmations()),
    }


@conn.mcp_tool(
    "wechat_send_text",
    "Send a plain-text WeChat message to a user who has an active cached context_token.",
    domain="im",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "required": ["text"],
        "properties": {
            "userId": {
                "type": "string",
                "description": "Target WeChat user ID (defaults to configured ownerUserId)",
            },
            "text": {
                "type": "string",
                "description": "Plain-text message content to send",
            },
        },
    },
)
async def mcp_wechat_send_text(args: Dict[str, Any]) -> Dict[str, Any]:
    if not state.kv_loaded:
        await state.load_from_kv()
    if state.session_expired:
        raise RuntimeError("WeChat session expired (errcode -14); please re-scan QR code in Connector settings.")
    user_id = strip_wechat_prefix(str(args.get("userId") or client.owner_user_id or ""))
    text = str(args.get("text") or "").strip()
    if not user_id:
        raise ValueError("userId is required when ownerUserId is not configured")
    if not text:
        raise ValueError("text must not be empty")
    context_token = state.get_context_token(user_id)
    if not context_token:
        raise RuntimeError(
            f"No active WeChat context_token for user '{user_id}'; ask the user to send a WeChat message to the bot first."
        )
    secrets_list = [client.bot_token, context_token]
    try:
        ext_id, num_chunks = await client.send_text(user_id, text, context_token)
    except ILinkSessionExpiredError as exc:
        await _report_session_expired(
            "WeChat session expired (errcode -14); please re-scan QR code in Connector settings."
        )
        raise RuntimeError(redact_sensitive_text(str(exc), secrets_list)) from exc
    except (ILinkApiError, ILinkHttpError, urllib.error.URLError, TimeoutError, socket.timeout, OSError) as exc:
        raise RuntimeError(redact_sensitive_text(str(exc), secrets_list)) from exc
    return {
        "ok": True,
        "userId": user_id,
        "messageId": ext_id,
        "chunks": num_chunks,
    }


# ---------- Long-Polling Loop ----------


_poll_task: Optional[asyncio.Task[None]] = None


def _consume_detached_future(fut: asyncio.Future[Any]) -> None:
    if not fut.cancelled():
        with contextlib.suppress(Exception):
            fut.exception()


async def ilink_poll_loop(
    *,
    stop_event: Optional[asyncio.Event] = None,
    max_cycles: Optional[int] = None,
) -> None:
    """Long-poll iLink `/ilink/bot/getupdates` until stopped or session expires (`-14`)."""
    stop_ev = stop_event if stop_event is not None else conn._stop
    if not client.bot_token:
        await conn.report_status("degraded", "Configure botToken via QR login to start WeChat polling")
        return
    try:
        _ = client.base_url
    except ValueError as exc:
        await conn.report_status("error", str(exc))
        return

    backoff = 1.0
    while not state.kv_loaded and not stop_ev.is_set() and not conn._stop.is_set():
        try:
            await state.load_from_kv()
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            safe = redact_sensitive_text(str(exc), [client.bot_token])
            sys.stderr.write(f"[wechat-ilink] KV load error: {safe}\n")
            sys.stderr.flush()
            with contextlib.suppress(Exception):
                await conn.report_status("degraded", f"Waiting for KV state: {safe[:160]}")
            try:
                await asyncio.wait_for(stop_ev.wait(), timeout=backoff)
                return
            except asyncio.TimeoutError:
                pass
            backoff = min(backoff * 2.0, 30.0)

    if stop_ev.is_set() or conn._stop.is_set():
        return
    if state.session_expired:
        await conn.report_status(
            "error",
            "WeChat session expired (errcode -14); please re-scan QR code in Connector settings.",
        )
        return

    degraded = False
    await conn.report_status("ok", f"WeChat iLink polling active (bot={client.bot_id or 'ready'})")

    backoff = 1.0
    cycles = 0
    while not stop_ev.is_set() and not conn._stop.is_set() and not state.session_expired:
        if max_cycles is not None and cycles >= max_cycles:
            break
        cycles += 1
        poll_fut: Optional[asyncio.Future[Any]] = None
        stop_wait: Optional[asyncio.Task[Any]] = None
        try:
            poll_fut = asyncio.ensure_future(client.get_updates(state.updates_buf, timeout=client.poll_timeout_sec))
            stop_wait = asyncio.create_task(stop_ev.wait())
            done, _ = await asyncio.wait({poll_fut, stop_wait}, return_when=asyncio.FIRST_COMPLETED)
            if stop_wait in done and stop_ev.is_set():
                if not poll_fut.done():
                    poll_fut.cancel()
                else:
                    _consume_detached_future(poll_fut)
                poll_fut.add_done_callback(_consume_detached_future)
                return
            resp = poll_fut.result()
        except asyncio.CancelledError:
            if poll_fut is not None:
                if not poll_fut.done():
                    poll_fut.cancel()
                else:
                    _consume_detached_future(poll_fut)
                poll_fut.add_done_callback(_consume_detached_future)
            raise
        except ILinkSessionExpiredError:
            await _report_session_expired(
                "WeChat session expired (errcode -14); please re-scan QR code in Connector settings."
            )
            return
        except Exception as exc:
            if _is_timeout_error(exc):
                # Normal long-poll idle cycle timeout.
                backoff = 1.0
                continue
            safe = redact_sensitive_text(str(exc), [client.bot_token])
            sys.stderr.write(f"[wechat-ilink] getupdates error: {safe}\n")
            sys.stderr.flush()
            degraded = True
            try:
                await conn.report_status("degraded", f"WeChat polling error: {safe[:160]}")
            except Exception:
                pass
            if max_cycles is None or cycles < max_cycles:
                try:
                    await asyncio.wait_for(stop_ev.wait(), timeout=backoff)
                    return
                except asyncio.TimeoutError:
                    pass
                backoff = min(backoff * 2.0, 30.0)
            continue
        finally:
            if stop_wait is not None:
                stop_wait.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await stop_wait

        if degraded:
            degraded = False
            try:
                await conn.report_status("ok", f"WeChat iLink polling active (bot={client.bot_id or 'ready'})")
            except Exception:
                pass

        msgs = resp.get("msgs")
        batch_failed = False
        if isinstance(msgs, list):
            for msg in msgs:
                if not isinstance(msg, dict):
                    continue
                try:
                    await handle_inbound_message(msg)
                except asyncio.CancelledError:
                    raise
                except Exception as exc:
                    batch_failed = True
                    safe = redact_sensitive_text(str(exc), [client.bot_token])
                    sys.stderr.write(f"[wechat-ilink] inbound message error: {safe}\n")
                    sys.stderr.flush()
                    break

        if batch_failed:
            # Never advance updates_buf when an inbound message fails transiently so the batch is retried.
            if max_cycles is None or cycles < max_cycles:
                try:
                    await asyncio.wait_for(stop_ev.wait(), timeout=backoff)
                    return
                except asyncio.TimeoutError:
                    pass
                backoff = min(backoff * 2.0, 30.0)
            continue

        backoff = 1.0
        new_buf = resp.get("get_updates_buf")
        if isinstance(new_buf, str) and new_buf and new_buf != state.updates_buf:
            await state.save_updates_buf(new_buf)


@conn.on_ready
async def on_ready() -> None:
    global _poll_task
    if state.session_expired:
        with contextlib.suppress(Exception):
            await conn.report_status(
                "error",
                "WeChat session expired (errcode -14); please re-scan QR code in Connector settings.",
            )
        return
    if _poll_task is not None and not _poll_task.done():
        return
    _poll_task = conn._spawn_task(ilink_poll_loop())


@conn.on_shutdown
async def on_shutdown() -> None:
    global _poll_task
    task = _poll_task
    _poll_task = None
    if task is not None and not task.done():
        task.cancel()
        with contextlib.suppress(asyncio.CancelledError, Exception):
            await task


# ---------- CLI Modes: `--auth` & `--check-config` ----------


def _reconfigure_stdio_utf8() -> None:
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        reconf = getattr(stream, "reconfigure", None)
        if callable(reconf):
            with contextlib.suppress(Exception):
                reconf(encoding="utf-8", errors="replace")


class _DeadlineInputReader:
    """Portable (POSIX + Windows) bounded-timeout reader over `AuthChannel.read_input()`."""

    def __init__(self, channel: AuthChannel) -> None:
        self._ch = channel
        self._req_q: "queue.Queue[None]" = queue.Queue()
        self._res_q: "queue.Queue[Tuple[str, Optional[Dict[str, Any]]]]" = queue.Queue()
        self._thread: Optional[threading.Thread] = None
        self._inflight = False

    def _worker(self) -> None:
        while True:
            self._req_q.get()
            try:
                item = self._ch.read_input()
            except Exception:
                self._res_q.put(("eof", None))
                return
            if item is None:
                self._res_q.put(("eof", None))
                return
            self._res_q.put(("ok", item))

    def read(self, timeout_sec: float) -> Tuple[str, Optional[Dict[str, Any]]]:
        if timeout_sec <= 0:
            return "timeout", None
        if self._thread is None:
            self._thread = threading.Thread(target=self._worker, name="wechat-auth-stdin", daemon=True)
            self._thread.start()
        if not self._inflight:
            self._inflight = True
            self._req_q.put(None)
        try:
            kind, val = self._res_q.get(timeout=timeout_sec)
            self._inflight = False
            return kind, val
        except queue.Empty:
            return "timeout", None


def run_auth(
    *,
    channel: Optional[AuthChannel] = None,
    total_timeout_sec: Optional[float] = None,
    poll_timeout_sec: Optional[float] = None,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> int:
    """Interactive QR code authentication flow for `--auth`."""
    _reconfigure_stdio_utf8()
    ch = channel if channel is not None else AuthChannel()
    input_reader = _DeadlineInputReader(ch)
    raw_base_url = cfg_str("baseUrl", "WECHAT_ILINK_BASE_URL", DEFAULT_BASE_URL)
    sk_route_tag = cfg_str("skRouteTag", "WECHAT_ILINK_SK_ROUTE_TAG", "")

    try:
        base_url = validate_ilink_base_url(raw_base_url)
    except ValueError as exc:
        ch.emit_error(str(exc), retryable=False)
        return 1

    allow_loopback_http = is_loopback_http_url(base_url)
    total_cap = (
        float(total_timeout_sec)
        if total_timeout_sec is not None
        else float(os.environ.get("WECHAT_ILINK_AUTH_TIMEOUT_SEC") or DEFAULT_AUTH_TOTAL_TIMEOUT_SEC)
    )
    req_poll_cap = (
        float(poll_timeout_sec)
        if poll_timeout_sec is not None
        else float(os.environ.get("WECHAT_ILINK_AUTH_POLL_TIMEOUT_SEC") or DEFAULT_AUTH_POLL_TIMEOUT_SEC)
    )

    try:
        qr_resp = client.get_bot_qrcode_sync(base_url=base_url, sk_route_tag=sk_route_tag, timeout=15.0)
    except Exception as exc:
        ch.emit_error(
            f"Failed to fetch WeChat login QR code: {redact_sensitive_text(str(exc))}",
            retryable=True,
        )
        return 1

    qrcode = str(qr_resp.get("qrcode") or "").strip()
    qr_img_content = str(qr_resp.get("qrcode_img_content") or "").strip()
    if not qrcode or not qr_img_content:
        ch.emit_error("WeChat iLink returned an incomplete QR code response", retryable=True)
        return 1

    ch.emit_qr(
        qr_content=qr_img_content,
        expires_in_sec=int(total_cap),
        hint="Scan with WeChat on your phone to connect",
    )

    deadline = time.monotonic() + total_cap
    current_base_url = base_url
    scanned_emitted = False
    pending_verify_code = ""
    qr_refresh_count = 1
    consecutive_errors = 0

    def _refresh_qr(hint_text: str) -> bool:
        nonlocal qrcode, qr_img_content, current_base_url, scanned_emitted, pending_verify_code
        try:
            refreshed = client.get_bot_qrcode_sync(base_url=base_url, sk_route_tag=sk_route_tag, timeout=15.0)
        except Exception as exc:
            ch.emit_error(
                f"Failed to refresh WeChat login QR code: {redact_sensitive_text(str(exc))}",
                retryable=True,
            )
            return False
        new_qr = str(refreshed.get("qrcode") or "").strip()
        new_img = str(refreshed.get("qrcode_img_content") or "").strip()
        if not new_qr or not new_img:
            ch.emit_error("WeChat iLink returned an incomplete refreshed QR code response", retryable=True)
            return False
        qrcode = new_qr
        qr_img_content = new_img
        current_base_url = base_url
        scanned_emitted = False
        pending_verify_code = ""
        rem_sec = max(1, int(deadline - time.monotonic()))
        ch.emit_qr(qr_content=qr_img_content, expires_in_sec=rem_sec, hint=hint_text)
        return True

    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            ch.emit_expired("WeChat QR code expired")
            return 0

        req_timeout = min(req_poll_cap, max(1.0, remaining))
        t0 = time.monotonic()
        try:
            status_resp = client.get_qrcode_status_sync(
                qrcode,
                base_url=current_base_url,
                sk_route_tag=sk_route_tag,
                verify_code=pending_verify_code or None,
                timeout=req_timeout,
            )
        except Exception as exc:
            if _is_timeout_error(exc):
                continue
            extra_secrets = [pending_verify_code] if pending_verify_code else None
            if isinstance(exc, ILinkSessionExpiredError):
                ch.emit_error(redact_sensitive_text(str(exc), extra_secrets), retryable=True)
                return 1
            if isinstance(exc, ILinkHttpError) and 300 <= exc.status_code < 500 and exc.status_code not in (408, 429):
                ch.emit_error(redact_sensitive_text(str(exc), extra_secrets), retryable=True)
                return 1
            # Gateway timeout (e.g., 524/504/502) or transient network blip: keep retrying cleanly.
            consecutive_errors += 1
            if consecutive_errors >= 5:
                ch.emit_error(
                    f"WeChat QR status polling failed: {redact_sensitive_text(str(exc), extra_secrets)}",
                    retryable=True,
                )
                return 1
            sleep_fn(min(1.0, max(0.05, deadline - time.monotonic())))
            continue

        consecutive_errors = 0
        status = str(status_resp.get("status") or "").strip().lower()

        if status == "wait":
            if time.monotonic() - t0 < 0.05:
                sleep_fn(0.05)
            continue

        if status == "scaned_but_redirect":
            prev_base = current_base_url
            redirect_host = str(status_resp.get("redirect_host") or "").strip()
            if redirect_host:
                try:
                    current_base_url = resolve_redirect_base_url(
                        redirect_host,
                        allow_loopback_http=allow_loopback_http,
                    )
                    if current_base_url != prev_base:
                        sys.stderr.write(f"[wechat-ilink auth] IDC redirect -> {current_base_url}\n")
                        sys.stderr.flush()
                except ValueError as exc:
                    sys.stderr.write(f"[wechat-ilink auth] ignoring invalid redirect_host: {exc}\n")
                    sys.stderr.flush()
            if not scanned_emitted:
                scanned_emitted = True
                ch.emit_status("scanned")
            # Throttle if redirect_host was missing, rejected, or unchanged so a misbehaving server cannot hot-spin.
            if current_base_url == prev_base and time.monotonic() - t0 < 0.05:
                sleep_fn(0.2)
            continue

        if status in ("scaned", "scanned"):
            if pending_verify_code:
                pending_verify_code = ""
            if not scanned_emitted:
                scanned_emitted = True
                ch.emit_status("scanned")
            if time.monotonic() - t0 < 0.05:
                sleep_fn(0.05)
            continue

        if status == "need_verifycode":
            verify_schema = {
                "required": ["verifyCode"],
                "properties": {
                    "verifyCode": {
                        "type": "string",
                        "title": "WeChat Verification Code",
                    }
                },
            }
            prompt = (
                "The verification code did not match. Please re-enter the number shown in WeChat:"
                if pending_verify_code
                else "Enter the verification number shown in WeChat on your phone to continue:"
            )
            while True:
                rem_input = deadline - time.monotonic()
                if rem_input <= 0:
                    ch.emit_expired("WeChat QR code expired")
                    return 0
                ch.request_input(prompt, verify_schema)
                read_status, submitted = input_reader.read(rem_input)
                if read_status == "timeout":
                    ch.emit_expired("WeChat QR code expired")
                    return 0
                if read_status == "eof" or submitted is None:
                    ch.emit_cancelled("WeChat QR verification cancelled")
                    return 0
                code = str(submitted.get("verifyCode") or "").strip()
                if code:
                    pending_verify_code = code
                    scanned_emitted = False
                    ch.emit_status("working", message="Verifying WeChat pairing code...")
                    break
                # Empty submission: re-prompt immediately without polling or re-sending any previous wrong code.
                prompt = "Verification code cannot be empty. Please enter the number shown in WeChat:"
            continue

        if status == "verify_code_blocked":
            pending_verify_code = ""
            qr_refresh_count += 1
            if qr_refresh_count > MAX_QR_REFRESH_COUNT:
                ch.emit_error(
                    "Too many incorrect verification code attempts; please refresh QR code and retry.",
                    retryable=True,
                )
                return 1
            if not _refresh_qr("Verification code blocked; scan the refreshed QR code in WeChat"):
                return 1
            continue

        if status == "binded_redirect":
            ch.emit_error(
                "This WeChat bot is already connected elsewhere; reuse the existing connector or unlink and retry.",
                retryable=True,
            )
            return 1

        if status == "expired":
            qr_refresh_count += 1
            if qr_refresh_count > MAX_QR_REFRESH_COUNT:
                ch.emit_expired("WeChat QR code expired")
                return 0
            if not _refresh_qr("QR code refreshed; scan the new code with WeChat on your phone"):
                return 1
            continue

        if status == "confirmed":
            bot_token = str(status_resp.get("bot_token") or "").strip()
            if not bot_token:
                ch.emit_error("WeChat login confirmed without a bot_token", retryable=True)
                return 1
            bot_id = str(status_resp.get("ilink_bot_id") or "").strip()
            owner_id = str(status_resp.get("ilink_user_id") or "").strip()
            returned_base = str(status_resp.get("baseurl") or "").strip()

            effective_base = current_base_url
            if returned_base:
                try:
                    validated = validate_ilink_base_url(
                        returned_base,
                        allow_loopback_http=allow_loopback_http,
                    )
                    ret_host = (urllib.parse.urlparse(validated).hostname or "").lower()
                    if allow_loopback_http or not is_restricted_redirect_host(ret_host):
                        effective_base = validated
                except ValueError:
                    effective_base = current_base_url

            config_patch: Dict[str, Any] = {
                "botToken": bot_token,
                "baseUrl": effective_base,
            }
            if bot_id:
                config_patch["botId"] = bot_id
            if owner_id:
                config_patch["ownerUserId"] = owner_id
            account_label = bot_id or owner_id or None
            owner_hint = {"id": owner_id, "label": owner_id} if owner_id else None
            ch.emit_confirmed(
                config_patch,
                account_label=account_label,
                owner_hint=owner_hint,
            )
            return 0

        # Unknown transient status: log sanitized state and avoid tight spin.
        sys.stderr.write(f"[wechat-ilink auth] ignoring unknown status={status!r}\n")
        sys.stderr.flush()
        sleep_fn(0.2)


def _check_config() -> int:
    """Validate baseUrl, botToken, and perform a lightweight authenticated iLink probe."""
    _reconfigure_stdio_utf8()
    bot_token = client.bot_token
    if not bot_token:
        print(json.dumps({"ok": False, "error": "Bot token is required; scan QR code to connect"}))
        return 1
    try:
        base_url = client.base_url
    except ValueError as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        return 1

    raw_timeout = os.environ.get("WECHAT_ILINK_CHECK_CONFIG_TIMEOUT_SEC", "").strip()
    check_timeout = DEFAULT_CHECK_CONFIG_TIMEOUT_SEC
    if raw_timeout:
        with contextlib.suppress(ValueError):
            parsed_t = float(raw_timeout)
            if 0.05 <= parsed_t <= 30.0:
                check_timeout = parsed_t

    try:
        client.get_updates_sync(
            "",
            base_url=base_url,
            bot_token=bot_token,
            sk_route_tag=client.sk_route_tag,
            timeout=check_timeout,
        )
        print(json.dumps({"ok": True, "detail": "WeChat iLink credentials verified"}))
        return 0
    except (TimeoutError, socket.timeout):
        # Connected and sent authenticated request; iLink held the idle long-poll open without auth rejection.
        print(json.dumps({"ok": True, "detail": "WeChat iLink long-poll connected (credentials accepted)"}))
        return 0
    except ILinkSessionExpiredError as exc:
        print(json.dumps({"ok": False, "error": redact_sensitive_text(str(exc), [bot_token])}))
        return 1
    except ILinkApiError as exc:
        print(json.dumps({"ok": False, "error": redact_sensitive_text(str(exc), [bot_token])}))
        return 1
    except ILinkHttpError as exc:
        print(json.dumps({"ok": False, "error": redact_sensitive_text(str(exc), [bot_token])}))
        return 1
    except urllib.error.URLError as exc:
        safe = redact_sensitive_text(str(exc), [bot_token])
        print(json.dumps({"ok": False, "error": f"Unable to reach WeChat iLink API: {safe}"}))
        return 1
    except Exception as exc:
        safe = redact_sensitive_text(str(exc), [bot_token])
        print(json.dumps({"ok": False, "error": f"Unable to reach WeChat iLink API: {safe}"}))
        return 1


if __name__ == "__main__":
    if "--auth" in sys.argv:
        raise SystemExit(run_auth())
    if "--check-config" in sys.argv:
        raise SystemExit(_check_config())
    asyncio.run(conn.run())
