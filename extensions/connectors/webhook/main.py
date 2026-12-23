#!/usr/bin/env python3
"""Official Universal Webhook Gateway Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- Inbound HTTP listener with bounded body reading, Origin/CSRF rejection, and Bearer / Token / HMAC-SHA256 auth
- Built-in payload parsers for Sentry, Prometheus Alertmanager, Grafana, GitHub, GitLab, and Generic JSON/text
- Outbound delivery presets for generic_json, feishu_webhook, wecom_webhook, dingtalk_webhook,
  slack_webhook, bark, and ntfy
- Connection-time SSRF protection (pinned DNS resolution + peer IP verification + NoRedirect + TLS SNI)
- Standard MCP server (`webhook`) exposing `webhook_status` and `webhook_send`
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import dataclasses
import email.utils
import errno
import hashlib
import hmac
import http.client
import ipaddress
import json
import math
import os
import re
import signal
import socket
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import OrderedDict, deque
from concurrent.futures import Future as ConcurrentFuture
from concurrent.futures import TimeoutError as ConcurrentTimeoutError
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Set, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError, YcpConnector  # noqa: E402

PROMPT_HINT = """Universal Webhook Gateway connector.
- Receives inbound HTTP webhooks from Sentry, Prometheus Alertmanager, Grafana, GitHub, GitLab, or any generic JSON/text producer; alerts include structured `routing.priority` and `meta.severity`, and Alertmanager firing/resolved events correlate on a shared thread id.
- Delivers outbound notifications and replies using presets (generic_json, feishu_webhook, wecom_webhook, dingtalk_webhook, slack_webhook, bark, ntfy) with connection-time SSRF and no-redirect protection.
- Exposes a standard MCP server `webhook` (`webhook_status`, `webhook_send`) via `yi_mcp` (`mcp_guide("webhook")`).
"""

VALID_PAYLOAD_PRESETS = frozenset({"auto", "generic", "sentry", "alertmanager", "grafana", "github", "gitlab"})
VALID_OUTBOUND_PRESETS = frozenset({
    "generic_json",
    "feishu_webhook",
    "wecom_webhook",
    "dingtalk_webhook",
    "slack_webhook",
    "bark",
    "ntfy",
})
BEARER_AUTH_OUTBOUND_PRESETS = frozenset({"generic_json", "bark", "ntfy"})
VALID_PRIORITIES = frozenset({"low", "normal", "high", "urgent"})

MIN_BODY_BYTES = 4096
DEFAULT_MAX_BODY_BYTES = 1048576
MAX_BODY_BYTES_CAP = 4194304
MAX_OUTBOUND_RESPONSE_BYTES = 65536
OUTBOUND_TIMEOUT_SEC = 15.0
INBOUND_PUSH_TIMEOUT_SEC = 15.0
INBOUND_REQUEST_DEADLINE_SEC = 15.0
INBOUND_MAX_CONCURRENT_REQUESTS = 64
INBOUND_RATE_LIMIT_MAX_REQUESTS = 120
INBOUND_RATE_LIMIT_WINDOW_SEC = 60.0
INBOX_PUSH_BATCH_SIZE = 50
MAX_CHUNK_LINE_BYTES = 256
MAX_CHUNK_TRAILER_LINES = 32
DEFAULT_LISTEN_HOST = "127.0.0.1"
DEFAULT_LISTEN_PORT = 19880
DEFAULT_LISTEN_PATH = "/webhook"

_URL_QUERY_RE = re.compile(r"((?:wss?|https?)://[^\s'\"<>?#]+)\?[^\s'\"<>#]+", re.IGNORECASE)
_HEADER_NAME_RE = re.compile(r"\A[!#$%&'*+\-.^_`|~0-9A-Za-z]+\Z")
_HEX64_RE = re.compile(r"\A[0-9a-fA-F]{64}\Z")
_CHUNK_HEX_RE = re.compile(rb"\A[0-9a-fA-F]{1,16}\Z")
_DIGITS_RE = re.compile(r"\A[0-9]+\Z")
_ISO_FRAC_RE = re.compile(r"(\.\d+)(?=(?:[+-]\d{2}:?\d{2}|[Zz])?$)")
_SLUG_BAD_RE = re.compile(r"[^A-Za-z0-9._:-]+")

_BLOCKED_IPV4_NETWORKS = (
    ipaddress.IPv4Network("0.0.0.0/8"),       # Unspecified / current network
    ipaddress.IPv4Network("10.0.0.0/8"),      # RFC 1918 private
    ipaddress.IPv4Network("100.64.0.0/10"),   # RFC 6598 CGNAT
    ipaddress.IPv4Network("127.0.0.0/8"),     # Loopback
    ipaddress.IPv4Network("169.254.0.0/16"),  # Link-local / cloud metadata
    ipaddress.IPv4Network("172.16.0.0/12"),   # RFC 1918 private
    ipaddress.IPv4Network("192.0.0.0/24"),    # IETF protocol assignments
    ipaddress.IPv4Network("192.0.2.0/24"),    # TEST-NET-1
    ipaddress.IPv4Network("192.168.0.0/16"),  # RFC 1918 private
    ipaddress.IPv4Network("198.18.0.0/15"),   # Benchmarking
    ipaddress.IPv4Network("198.51.100.0/24"), # TEST-NET-2
    ipaddress.IPv4Network("203.0.113.0/24"),  # TEST-NET-3
    ipaddress.IPv4Network("224.0.0.0/4"),     # Multicast
    ipaddress.IPv4Network("240.0.0.0/4"),     # Reserved & broadcast
)

_BLOCKED_IPV6_NETWORKS = (
    ipaddress.IPv6Network("::/128"),          # Unspecified
    ipaddress.IPv6Network("::1/128"),         # Loopback
    ipaddress.IPv6Network("::/96"),           # Deprecated IPv4-compatible
    ipaddress.IPv6Network("::ffff:0:0/96"),   # IPv4-mapped (checked via embedded IPv4 too)
    ipaddress.IPv6Network("100::/64"),        # Discard-only
    ipaddress.IPv6Network("2001:db8::/32"),   # Documentation
    ipaddress.IPv6Network("fc00::/7"),        # Unique Local Address (ULA)
    ipaddress.IPv6Network("fe80::/10"),       # Link-local
    ipaddress.IPv6Network("fec0::/10"),       # Deprecated site-local
    ipaddress.IPv6Network("ff00::/8"),        # Multicast
)

_NAT64_WELL_KNOWN = ipaddress.IPv6Network("64:ff9b::/96")
_NAT64_LOCAL = ipaddress.IPv6Network("64:ff9b:1::/48")


conn = YcpConnector(
    name="webhook",
    version="1.0.0",
    capabilities=["inbox", "outbox", "mcp"],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="webhook",
    mcp_description="Universal Webhook Gateway MCP server (inspect listener/outbound status and send outbound webhook messages)",
)


# ---------- Redaction & Security Helpers ----------


def redact_url_query(url: str) -> str:
    """Strip query parameters and credentials from a URL before logging or returning errors."""
    try:
        parsed = urllib.parse.urlsplit(url)
    except Exception:
        return "<invalid-url>"
    netloc = parsed.netloc
    if "@" in netloc:
        netloc = "<redacted>@" + netloc.rsplit("@", 1)[1]
    query = "<redacted>" if parsed.query else ""
    return urllib.parse.urlunsplit((parsed.scheme, netloc, parsed.path, query, parsed.fragment))


def redact_urls_in_text(text: str) -> str:
    """Redact query strings in any http(s)/ws(s) URLs appearing inside error or log text."""
    return _URL_QUERY_RE.sub(r"\1?<redacted>", text)


def redact_secrets(text: str, secrets_to_scrub: Sequence[str] = ()) -> str:
    """Scrub URL query parameters and configured secret values from log/error text."""
    out = redact_urls_in_text(text)
    for sec in secrets_to_scrub:
        if sec and len(sec) >= 3:
            out = out.replace(sec, "<redacted>")
    return out


def safe_url_origin(url: str) -> str:
    """Return only scheme + host[:port] without path or query so path-embedded tokens stay private."""
    if not url:
        return ""
    try:
        parsed = urllib.parse.urlsplit(url)
        host = parsed.hostname or ""
        if not parsed.scheme or not host:
            return ""
        host_fmt = f"[{host}]" if ":" in host else host
        port = parsed.port
        if port:
            return f"{parsed.scheme.lower()}://{host_fmt}:{port}"
        return f"{parsed.scheme.lower()}://{host_fmt}"
    except Exception:
        return ""


class SsrfBlockedError(ValueError):
    """Raised when an outbound URL or resolved IP violates SSRF protections."""


class ConfigValidationError(ValueError):
    """Raised when connector configuration fails validation."""


class _PayloadTooLargeError(Exception):
    """Internal exception raised when an inbound HTTP body exceeds maxBodyBytes."""


class _BadRequestBodyError(Exception):
    """Internal exception raised when an inbound HTTP body has invalid framing."""


class _LengthRequiredError(Exception):
    """Internal exception raised when a POST request omits both Content-Length and Transfer-Encoding."""


class _UnsupportedTransferEncodingError(Exception):
    """Internal exception raised when an unsupported Transfer-Encoding coding is received."""


def _is_ipv4_blocked(addr: ipaddress.IPv4Address) -> bool:
    if (
        addr.is_loopback
        or addr.is_unspecified
        or addr.is_private
        or addr.is_link_local
        or addr.is_multicast
        or addr.is_reserved
        or not addr.is_global
    ):
        return True
    return any(addr in net for net in _BLOCKED_IPV4_NETWORKS)


def is_ip_blocked(ip_str: str) -> bool:
    """Return True if the IP address falls into loopback, private, CGNAT, link-local, ULA, unspecified, multicast, or reserved ranges."""
    if not isinstance(ip_str, str) or not ip_str.strip():
        return True
    raw = ip_str.strip()
    if raw.startswith("[") and raw.endswith("]"):
        raw = raw[1:-1]
    # Any IPv6 zone identifier (e.g. fe80::1%eth0) is interface-local and must be blocked.
    if "%" in raw:
        return True
    try:
        addr = ipaddress.ip_address(raw)
    except ValueError:
        return True

    if isinstance(addr, ipaddress.IPv4Address):
        return _is_ipv4_blocked(addr)

    # IPv6 address checks, including embedded IPv4 forms.
    if addr.ipv4_mapped is not None:
        return _is_ipv4_blocked(addr.ipv4_mapped)
    if addr.sixtofour is not None and _is_ipv4_blocked(addr.sixtofour):
        return True
    if addr.teredo is not None:
        server_v4, client_v4 = addr.teredo
        if _is_ipv4_blocked(server_v4) or _is_ipv4_blocked(client_v4):
            return True
    if addr in _NAT64_WELL_KNOWN or addr in _NAT64_LOCAL:
        embedded = ipaddress.IPv4Address(int(addr) & 0xFFFFFFFF)
        if _is_ipv4_blocked(embedded):
            return True
    if (
        addr.is_loopback
        or addr.is_unspecified
        or addr.is_private
        or addr.is_link_local
        or addr.is_multicast
        or addr.is_reserved
        or addr.is_site_local
        or not addr.is_global
    ):
        return True
    return any(addr in net for net in _BLOCKED_IPV6_NETWORKS)


def _has_control_chars(value: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value)


def validate_outbound_url(url: str, *, allow_private: bool = False) -> urllib.parse.SplitResult:
    """Strictly validate an outbound webhook URL for scheme, credentials, control characters, and SSRF IP literals."""
    if not isinstance(url, str):
        raise SsrfBlockedError("Outbound URL must be a string")
    raw = url.strip()
    if not raw:
        raise SsrfBlockedError("Outbound URL must not be empty")
    if _has_control_chars(raw) or any(ch.isspace() for ch in raw) or "\\" in raw:
        raise SsrfBlockedError("Outbound URL contains disallowed control characters, whitespace, or backslashes")

    parsed = urllib.parse.urlsplit(raw)
    scheme = parsed.scheme.lower()
    if scheme not in ("http", "https"):
        raise SsrfBlockedError(f"Outbound URL scheme must be http or https, got {scheme!r}")
    if parsed.username is not None or parsed.password is not None:
        raise SsrfBlockedError("Outbound URL must not contain embedded user credentials")
    host = parsed.hostname
    if not host:
        raise SsrfBlockedError("Outbound URL must include a valid hostname")
    try:
        port = parsed.port
    except ValueError as exc:
        raise SsrfBlockedError(f"Outbound URL has invalid port: {exc}") from exc
    if port is not None and not (1 <= port <= 65535):
        raise SsrfBlockedError(f"Outbound URL port out of range: {port}")

    if not allow_private:
        lower_host = host.lower().rstrip(".")
        if lower_host == "localhost" or lower_host.endswith(".localhost"):
            raise SsrfBlockedError("Outbound requests to localhost are blocked by SSRF policy")
        try:
            # Check literal IPv4 / IPv6 addresses immediately (even without DNS).
            ipaddress.ip_address(host.split("%", 1)[0])
        except ValueError:
            pass
        else:
            if is_ip_blocked(host):
                raise SsrfBlockedError("Outbound target IP address is blocked by SSRF policy")

    return parsed


def _build_ssl_context() -> ssl.SSLContext:
    """Create a verified TLS context with macOS CA store fallback."""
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


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disallow all 3xx HTTP redirects so secrets are never leaked and SSRF checks cannot be bypassed."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        raise urllib.error.HTTPError(
            redact_url_query(req.full_url),
            code,
            f"HTTP redirect ({code}) is not allowed",
            headers,
            fp,
        )

    def http_error_302(self, req: Any, fp: Any, code: int, msg: str, headers: Any) -> Any:
        raise urllib.error.HTTPError(
            redact_url_query(req.full_url),
            code,
            f"HTTP redirect ({code}) is not allowed",
            headers,
            fp,
        )

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def _connect_verified_socket(
    host: str,
    port: int,
    timeout: Optional[float],
    *,
    allow_private: bool = False,
) -> Tuple[socket.socket, str]:
    """Resolve DNS once, verify all candidate IPs against SSRF policy, connect directly, and re-verify peer IP."""
    try:
        addr_infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError as exc:
        raise OSError(f"DNS resolution failed for {host!r}: {exc}") from exc
    if not addr_infos:
        raise OSError(f"No network addresses resolved for {host!r}")

    if not allow_private:
        for _af, _st, _pr, _cn, sockaddr in addr_infos:
            ip_candidate = str(sockaddr[0])
            if is_ip_blocked(ip_candidate):
                raise SsrfBlockedError(f"Outbound target resolved to blocked IP address ({ip_candidate})")

    last_err: Optional[OSError] = None
    for af, socktype, proto, _canonname, sockaddr in addr_infos:
        ip_candidate = str(sockaddr[0])
        if not allow_private and is_ip_blocked(ip_candidate):
            raise SsrfBlockedError(f"Outbound target resolved to blocked IP address ({ip_candidate})")
        sock: Optional[socket.socket] = None
        try:
            sock = socket.socket(af, socktype, proto)
            if timeout is not None:
                sock.settimeout(timeout)
            sock.connect(sockaddr)
            peer_ip = str(sock.getpeername()[0])
            if not allow_private and is_ip_blocked(peer_ip):
                sock.close()
                raise SsrfBlockedError(f"Connected peer IP address is blocked by SSRF policy ({peer_ip})")
            return sock, peer_ip
        except SsrfBlockedError:
            if sock is not None:
                with contextlib.suppress(Exception):
                    sock.close()
            raise
        except OSError as exc:
            last_err = exc
            if sock is not None:
                with contextlib.suppress(Exception):
                    sock.close()

    if last_err is not None:
        raise last_err
    raise OSError(f"Unable to connect to {host}:{port}")


class _SafeHTTPConnection(http.client.HTTPConnection):
    """HTTPConnection that pins DNS resolution and verifies connected IP at connect time."""

    def __init__(
        self,
        host: str,
        port: Optional[int] = None,
        timeout: Optional[float] = None,
        *,
        allow_private: bool = False,
        **kwargs: Any,
    ) -> None:
        if timeout is None:
            super().__init__(host, port=port, **kwargs)
        else:
            super().__init__(host, port=port, timeout=timeout, **kwargs)
        self._allow_private = allow_private
        self.connected_ip: Optional[str] = None

    def connect(self) -> None:
        sock, peer_ip = _connect_verified_socket(
            self.host,
            self.port,
            self.timeout,
            allow_private=self._allow_private,
        )
        self.connected_ip = peer_ip
        self.sock = sock


class _SafeHTTPSConnection(http.client.HTTPSConnection):
    """HTTPSConnection that verifies connected IP at connect time while preserving TLS SNI server_hostname."""

    def __init__(
        self,
        host: str,
        port: Optional[int] = None,
        timeout: Optional[float] = None,
        *,
        context: Optional[ssl.SSLContext] = None,
        allow_private: bool = False,
        **kwargs: Any,
    ) -> None:
        ctx = context or _SSL_CONTEXT
        if timeout is None:
            super().__init__(host, port=port, context=ctx, **kwargs)
        else:
            super().__init__(host, port=port, timeout=timeout, context=ctx, **kwargs)
        self._allow_private = allow_private
        self.connected_ip: Optional[str] = None

    def connect(self) -> None:
        sock, peer_ip = _connect_verified_socket(
            self.host,
            self.port,
            self.timeout,
            allow_private=self._allow_private,
        )
        self.connected_ip = peer_ip
        try:
            self.sock = self._context.wrap_socket(sock, server_hostname=self.host)
        except Exception:
            with contextlib.suppress(Exception):
                sock.close()
            raise


class _SafeHTTPHandler(urllib.request.HTTPHandler):
    def __init__(self, *, allow_private: bool = False) -> None:
        super().__init__()
        self._allow_private = allow_private

    def http_open(self, req: urllib.request.Request) -> Any:
        return self.do_open(_SafeHTTPConnection, req, allow_private=self._allow_private)


class _SafeHTTPSHandler(urllib.request.HTTPSHandler):
    def __init__(self, *, context: ssl.SSLContext, allow_private: bool = False) -> None:
        super().__init__(context=context)
        self._allow_private = allow_private

    def https_open(self, req: urllib.request.Request) -> Any:
        return self.do_open(
            _SafeHTTPSConnection,
            req,
            context=self._context,
            allow_private=self._allow_private,
        )


def _build_safe_opener(*, allow_private: bool) -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(
        urllib.request.ProxyHandler({}),
        NoRedirectHandler,
        _SafeHTTPHandler(allow_private=allow_private),
        _SafeHTTPSHandler(context=_SSL_CONTEXT, allow_private=allow_private),
    )


# ---------- Configuration ----------


@dataclasses.dataclass
class WebhookConfig:
    listen_enabled: bool = True
    listen_host: str = DEFAULT_LISTEN_HOST
    listen_port: int = DEFAULT_LISTEN_PORT
    listen_path: str = DEFAULT_LISTEN_PATH
    inbound_secret: str = ""
    payload_preset: str = "auto"
    outbound_url: str = ""
    outbound_preset: str = "generic_json"
    outbound_secret: str = ""
    outbound_headers: Dict[str, str] = dataclasses.field(default_factory=dict)
    allow_private_outbound: bool = False
    max_body_bytes: int = DEFAULT_MAX_BODY_BYTES


def _parse_bool(raw: Any, default: bool, field_name: str, *, strict: bool = False) -> bool:
    if raw is None or raw == "":
        return default
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, str):
        low = raw.strip().lower()
        if low in ("true", "1", "yes"):
            return True
        if low in ("false", "0", "no"):
            return False
    if strict:
        raise ConfigValidationError(f"Field '{field_name}' must be a boolean")
    return default


def _parse_int(raw: Any, default: int, field_name: str, *, strict: bool = False) -> int:
    if raw is None or raw == "":
        return default
    if isinstance(raw, bool):
        if strict:
            raise ConfigValidationError(f"Field '{field_name}' must be an integer")
        return default
    if isinstance(raw, int):
        return raw
    if isinstance(raw, str):
        stripped = raw.strip()
        if not stripped:
            return default
        try:
            return int(stripped, 10)
        except ValueError as exc:
            if strict:
                raise ConfigValidationError(f"Field '{field_name}' must be an integer") from exc
            return default
    if strict:
        raise ConfigValidationError(f"Field '{field_name}' must be an integer")
    return default


def parse_outbound_headers_json(raw: Any) -> Dict[str, str]:
    """Parse and strictly validate outboundHeadersJson (JSON object, no CR/LF or control chars)."""
    if raw is None:
        return {}
    if isinstance(raw, dict):
        obj = raw
    elif isinstance(raw, str):
        text = raw.strip()
        if not text:
            return {}
        try:
            obj = json.loads(text)
        except Exception as exc:
            raise ConfigValidationError(f"outboundHeadersJson is not valid JSON: {exc}") from exc
    else:
        raise ConfigValidationError("outboundHeadersJson must be a JSON object string")

    if not isinstance(obj, dict):
        raise ConfigValidationError("outboundHeadersJson must decode to a JSON object")

    cleaned: Dict[str, str] = {}
    for key, val in obj.items():
        if not isinstance(key, str) or not key.strip():
            raise ConfigValidationError("outboundHeadersJson header names must be non-empty strings")
        if "\r" in key or "\n" in key or not _HEADER_NAME_RE.fullmatch(key):
            raise ConfigValidationError(f"Invalid HTTP header name in outboundHeadersJson: {key!r}")
        if not isinstance(val, str):
            raise ConfigValidationError(f"Header value for {key!r} in outboundHeadersJson must be a string")
        if "\r" in val or "\n" in val or _has_control_chars(val):
            raise ConfigValidationError(f"Header value for {key!r} contains disallowed CR/LF or control characters")
        try:
            val.encode("latin-1")
        except UnicodeEncodeError as exc:
            raise ConfigValidationError(f"Header value for {key!r} must be latin-1 encodable for HTTP headers") from exc
        cleaned[key] = val
    return cleaned


def _validate_outbound_secret(secret: str, preset: str) -> None:
    """Validate outboundSecret for control characters and HTTP header encodability."""
    if not secret:
        return
    if _has_control_chars(secret):
        raise ConfigValidationError("outboundSecret must not contain CR/LF or control characters")
    if preset in BEARER_AUTH_OUTBOUND_PRESETS:
        try:
            secret.encode("latin-1")
        except UnicodeEncodeError as exc:
            raise ConfigValidationError(
                "outboundSecret must be latin-1 encodable when used as an HTTP Bearer token"
            ) from exc


def load_config(raw_cfg: Optional[Dict[str, Any]] = None, *, strict: bool = False) -> WebhookConfig:
    """Load and normalize connector configuration."""
    cfg = raw_cfg if isinstance(raw_cfg, dict) else (conn.config if isinstance(conn.config, dict) else {})

    listen_enabled = _parse_bool(cfg.get("listenEnabled"), True, "listenEnabled", strict=strict)
    allow_private = _parse_bool(cfg.get("allowPrivateOutbound"), False, "allowPrivateOutbound", strict=strict)

    raw_host = cfg.get("listenHost")
    listen_host = DEFAULT_LISTEN_HOST if raw_host is None or str(raw_host).strip() == "" else str(raw_host).strip()
    if strict and (_has_control_chars(listen_host) or any(ch.isspace() for ch in listen_host)):
        raise ConfigValidationError("listenHost contains disallowed whitespace or control characters")

    listen_port = _parse_int(cfg.get("listenPort"), DEFAULT_LISTEN_PORT, "listenPort", strict=strict)
    if strict and not (1 <= listen_port <= 65535):
        raise ConfigValidationError(f"listenPort must be between 1 and 65535, got {listen_port}")
    if not strict and not (1 <= listen_port <= 65535):
        listen_port = DEFAULT_LISTEN_PORT

    raw_path = cfg.get("listenPath")
    listen_path = DEFAULT_LISTEN_PATH if raw_path is None or str(raw_path).strip() == "" else str(raw_path).strip()
    if strict:
        if not listen_path.startswith("/"):
            raise ConfigValidationError(f"listenPath must start with '/', got {listen_path!r}")
        if _has_control_chars(listen_path) or any(ch.isspace() for ch in listen_path) or "?" in listen_path or "#" in listen_path:
            raise ConfigValidationError("listenPath must not contain whitespace, control characters, '?', or '#'")
    elif not listen_path.startswith("/"):
        listen_path = "/" + listen_path.lstrip("/")

    raw_payload_preset = cfg.get("payloadPreset")
    payload_preset = "auto" if raw_payload_preset is None or str(raw_payload_preset).strip() == "" else str(raw_payload_preset).strip().lower()
    if payload_preset not in VALID_PAYLOAD_PRESETS:
        if strict:
            raise ConfigValidationError(f"Unsupported payloadPreset: {payload_preset!r}")
        payload_preset = "auto"

    raw_outbound_preset = cfg.get("outboundPreset")
    outbound_preset = (
        "generic_json"
        if raw_outbound_preset is None or str(raw_outbound_preset).strip() == ""
        else str(raw_outbound_preset).strip().lower()
    )
    if outbound_preset not in VALID_OUTBOUND_PRESETS:
        if strict:
            raise ConfigValidationError(f"Unsupported outboundPreset: {outbound_preset!r}")
        outbound_preset = "generic_json"

    raw_max_body = _parse_int(cfg.get("maxBodyBytes"), DEFAULT_MAX_BODY_BYTES, "maxBodyBytes", strict=strict)
    max_body_bytes = max(MIN_BODY_BYTES, min(MAX_BODY_BYTES_CAP, raw_max_body))

    inbound_secret = str(cfg.get("inboundSecret") or "").strip()
    outbound_url = str(cfg.get("outboundUrl") or "").strip()
    outbound_secret = str(cfg.get("outboundSecret") or "").strip()

    if strict:
        _validate_outbound_secret(outbound_secret, outbound_preset)
        outbound_headers = parse_outbound_headers_json(cfg.get("outboundHeadersJson"))
    else:
        try:
            outbound_headers = parse_outbound_headers_json(cfg.get("outboundHeadersJson"))
        except ConfigValidationError:
            outbound_headers = {}

    return WebhookConfig(
        listen_enabled=listen_enabled,
        listen_host=listen_host,
        listen_port=listen_port,
        listen_path=listen_path,
        inbound_secret=inbound_secret,
        payload_preset=payload_preset,
        outbound_url=outbound_url,
        outbound_preset=outbound_preset,
        outbound_secret=outbound_secret,
        outbound_headers=outbound_headers,
        allow_private_outbound=allow_private,
        max_body_bytes=max_body_bytes,
    )


# ---------- Inbound Auth & Payload Parsers ----------


def _as_dict(val: Any) -> Dict[str, Any]:
    return val if isinstance(val, dict) else {}


def _as_list(val: Any) -> List[Any]:
    return val if isinstance(val, list) else []


def _as_str(val: Any, default: str = "") -> str:
    if val is None:
        return default
    if isinstance(val, str):
        return val.strip()
    if isinstance(val, (int, float)) and not isinstance(val, bool):
        return str(val)
    return default


def _first_str(mapping: Dict[str, Any], *keys: str) -> str:
    for key in keys:
        val = _as_str(mapping.get(key))
        if val:
            return val
    return ""


def _slug(value: str, fallback: str = "default", max_len: int = 80) -> str:
    cleaned = _SLUG_BAD_RE.sub("-", value.strip()).strip("-")
    return (cleaned or fallback)[:max_len]


def _normalize_headers(headers: Dict[str, Any]) -> Dict[str, str]:
    out: Dict[str, str] = {}
    for k, v in headers.items():
        if isinstance(k, str) and v is not None:
            out[k.lower()] = str(v)
    return out


def verify_inbound_auth(headers: Dict[str, Any], raw_body: bytes, secret: str) -> bool:
    """Verify inbound webhook authentication when inboundSecret is configured.

    Supported schemes (all compared via hmac.compare_digest):
    - Authorization: Bearer <secret>
    - X-Webhook-Token: <secret> (and X-Gitlab-Token: <secret>)
    - HMAC-SHA256 over raw body bytes in X-Webhook-Signature, X-Hub-Signature-256,
      X-Signature-256, or Sentry-Hook-Signature (accepts `sha256=<hex>` or raw `<hex>`).
    """
    if not secret:
        return True
    hdrs = _normalize_headers(headers)
    secret_bytes = secret.encode("utf-8")

    # 1. Authorization: Bearer <secret>
    auth_val = hdrs.get("authorization", "").strip()
    if auth_val:
        parts = auth_val.split(None, 1)
        if len(parts) == 2 and parts[0].lower() == "bearer":
            if hmac.compare_digest(parts[1].strip().encode("utf-8"), secret_bytes):
                return True

    # 2. Direct token header
    for token_hdr in ("x-webhook-token", "x-gitlab-token"):
        tok = hdrs.get(token_hdr, "").strip()
        if tok and hmac.compare_digest(tok.encode("utf-8"), secret_bytes):
            return True

    # 3. HMAC-SHA256 over raw request body bytes
    expected_hex = hmac.new(secret_bytes, raw_body, hashlib.sha256).hexdigest().encode("ascii")
    for sig_hdr in ("x-webhook-signature", "x-hub-signature-256", "x-signature-256", "sentry-hook-signature"):
        raw_sig = hdrs.get(sig_hdr, "").strip()
        if not raw_sig:
            continue
        candidate = raw_sig[7:].strip() if raw_sig.lower().startswith("sha256=") else raw_sig
        if _HEX64_RE.fullmatch(candidate):
            if hmac.compare_digest(candidate.lower().encode("ascii"), expected_hex):
                return True

    return False


def normalize_severity_and_priority(
    raw_severity: str,
    *,
    default_severity: str = "info",
    default_priority: str = "normal",
    warning_is_high: bool = False,
) -> Tuple[str, str]:
    """Map an arbitrary severity/level/priority string into (priority, severity)."""
    sev = raw_severity.strip().lower()
    if not sev:
        return default_priority, default_severity
    if sev in ("urgent", "critical", "crit", "fatal", "emergency", "emerg", "p0", "sev0", "sev1", "s0", "page"):
        return "urgent", sev
    if sev in ("high", "error", "err", "major", "alert", "alerting", "firing", "failure", "failed", "timed_out", "p1", "sev2", "s1"):
        return "high", sev
    if sev in ("warning", "warn"):
        return ("high" if warning_is_high else "normal"), "warning"
    if sev in ("normal", "medium", "moderate", "info", "informational", "ok", "resolved", "success", "passed", "p2", "sev3", "no_data", "paused", "pending"):
        return "normal", sev
    if sev in ("low", "debug", "trace", "minor", "none", "p3", "p4", "sev4"):
        return "low", sev
    return default_priority, sev


def _parse_iso_ms(raw: Any, fallback_ms: int) -> int:
    if isinstance(raw, (int, float)) and not isinstance(raw, bool):
        if not math.isfinite(raw):
            return fallback_ms
        val = int(raw)
        if val <= 0:
            return fallback_ms
        return val * 1000 if val < 10_000_000_000 else val
    if not isinstance(raw, str) or not raw.strip():
        return fallback_ms
    text = raw.strip()
    if _DIGITS_RE.fullmatch(text):
        val = int(text, 10)
        return val * 1000 if val < 10_000_000_000 else val
    try:
        iso = text[:-1] + "+00:00" if text.endswith(("Z", "z")) else text
        # Normalize fractional seconds to 6 digits so Python 3.10 parses Alertmanager nanosecond timestamps cleanly.
        iso = _ISO_FRAC_RE.sub(lambda m: "." + m.group(1)[1:7].ljust(6, "0"), iso, count=1)
        dt = datetime.fromisoformat(iso)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        if dt.year <= 1970:
            return fallback_ms
        return int(dt.timestamp() * 1000)
    except Exception:
        return fallback_ms


def _canonical_body_hash(payload: Any, raw_body: bytes, bucket_ms: Optional[int] = None) -> str:
    if payload is not None:
        try:
            canon = json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        except Exception:
            canon = raw_body
    else:
        canon = raw_body
    h = hashlib.sha256(canon)
    if bucket_ms is not None:
        h.update(f"|{int(bucket_ms // 60000)}".encode("ascii"))
    return h.hexdigest()


def _build_inbox_event(
    *,
    event_id: str,
    event_type: str,
    text: str,
    thread_id: str,
    sender_id: str,
    sender_name: str,
    sender_role: str = "bot",
    channel_id: Optional[str] = None,
    channel_name: Optional[str] = None,
    is_thread_scoped: bool = True,
    priority: str = "normal",
    severity: str = "info",
    preset: str = "generic",
    url: Optional[str] = None,
    bot_id: Optional[str] = None,
    occurred_at: Optional[int] = None,
    meta: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    """Build a schema-compliant YCP v1.0 InboxEvent dict."""
    norm_prio = priority if priority in VALID_PRIORITIES else "normal"
    norm_role = sender_role if sender_role in ("owner", "user", "bot", "system") else "bot"
    merged_meta: Dict[str, Any] = dict(meta or {})
    merged_meta["preset"] = preset
    merged_meta["severity"] = severity or "info"

    ev: Dict[str, Any] = {
        "eventId": str(event_id)[:256],
        "source": f"webhook:{preset}",
        "type": event_type[:128],
        "thread": {
            "id": str(thread_id or "webhook:default")[:256],
            "channelType": "webhook",
            "isThreadScoped": bool(is_thread_scoped),
        },
        "sender": {
            "id": str(sender_id or "webhook")[:128],
            "name": str(sender_name or "Webhook")[:128],
            "role": norm_role,
        },
        "content": {
            "text": text or "(empty webhook payload)",
            "format": "markdown",
            "attachments": [],
        },
        "routing": {
            "addressed": True,
            "priority": norm_prio,
        },
        "occurredAt": int(occurred_at or time.time() * 1000),
        "meta": merged_meta,
    }
    if channel_id:
        ev["thread"]["channelId"] = str(channel_id)[:128]
    if channel_name:
        ev["thread"]["channelName"] = str(channel_name)[:128]
    if url:
        ev["url"] = str(url)
    if bot_id:
        ev["botId"] = str(bot_id)
    return ev


def detect_payload_preset(headers: Dict[str, Any], payload: Any) -> str:
    """Auto-detect inbound webhook payload format from HTTP headers and JSON structure."""
    hdrs = _normalize_headers(headers)
    if hdrs.get("x-github-event"):
        return "github"
    if hdrs.get("x-gitlab-event"):
        return "gitlab"
    if hdrs.get("sentry-hook-resource") or hdrs.get("sentry-hook-signature"):
        return "sentry"

    if not isinstance(payload, dict):
        return "generic"

    # Grafana (Classic or Unified Alerting)
    state_val = _as_str(payload.get("state")).lower()
    if (
        "ruleName" in payload
        or "ruleUrl" in payload
        or "ruleId" in payload
        or "evalMatches" in payload
        or "orgId" in payload
        or "dashboardId" in payload
        or "panelId" in payload
        or "imageUrl" in payload
        or (
            state_val in ("alerting", "no_data")
            and "alerts" not in payload
            and "repository" not in payload
            and "object_kind" not in payload
        )
    ):
        return "grafana"

    # Prometheus Alertmanager
    alerts = payload.get("alerts")
    if isinstance(alerts, list) and (
        "receiver" in payload
        or "groupKey" in payload
        or "groupLabels" in payload
        or "commonLabels" in payload
        or (alerts and isinstance(alerts[0], dict) and ("labels" in alerts[0] or "fingerprint" in alerts[0]))
    ):
        return "alertmanager"

    # Sentry (Integration or Classic webhook)
    data_obj = _as_dict(payload.get("data"))
    if ("issue" in data_obj or "error" in data_obj) and ("action" in payload or "installation" in payload):
        return "sentry"
    if (
        ("project" in payload or "project_name" in payload or "project_slug" in payload)
        and (
            "culprit" in payload
            or isinstance(payload.get("event"), dict)
            or ("sentry" in _as_str(payload.get("url")).lower())
        )
    ):
        return "sentry"

    # GitLab body fallback (when X-Gitlab-Event header was stripped by a proxy)
    if _as_str(payload.get("object_kind")).lower() in (
        "push",
        "tag_push",
        "issue",
        "note",
        "merge_request",
        "pipeline",
        "build",
        "job",
    ) and isinstance(payload.get("project"), dict):
        return "gitlab"

    # GitHub body fallback (when X-GitHub-Event header was stripped by a proxy)
    repo_obj = _as_dict(payload.get("repository"))
    if repo_obj and "github.com" in _as_str(repo_obj.get("html_url")).lower():
        return "github"

    return "generic"


def parse_sentry_payload(
    payload: Dict[str, Any],
    headers: Dict[str, str],
    raw_body: bytes,
    now_ms: int,
) -> List[Dict[str, Any]]:
    data = _as_dict(payload.get("data"))
    issue = _as_dict(data.get("issue"))
    error_obj = _as_dict(data.get("error"))
    event_obj = _as_dict(data.get("event")) or _as_dict(payload.get("event"))

    project_raw = issue.get("project") or payload.get("project")
    if isinstance(project_raw, dict):
        project = _first_str(project_raw, "name", "slug", "id")
    else:
        project = _first_str(payload, "project_name", "project_slug", "project") or _as_str(project_raw)

    title = (
        _first_str(issue, "title")
        or _first_str(error_obj, "title")
        or _first_str(event_obj, "title", "message")
        or _first_str(payload, "title", "message")
        or "Sentry Alert"
    )
    culprit = (
        _first_str(issue, "culprit")
        or _first_str(error_obj, "culprit")
        or _first_str(event_obj, "culprit")
        or _first_str(payload, "culprit")
    )
    level = (
        _first_str(issue, "level")
        or _first_str(error_obj, "level")
        or _first_str(event_obj, "level")
        or _first_str(payload, "level")
        or "error"
    )
    url = (
        _first_str(issue, "permalink", "url")
        or _first_str(error_obj, "web_url", "url")
        or _first_str(event_obj, "web_url", "url")
        or _first_str(data, "web_url", "url")
        or _first_str(payload, "url")
    )
    action = _first_str(payload, "action")
    issue_id = _first_str(issue, "id", "shortId") or _first_str(payload, "id")
    raw_event_id = (
        _first_str(event_obj, "event_id", "id")
        or _first_str(error_obj, "event_id", "id")
        or headers.get("request-id", "").strip()
    )
    if raw_event_id:
        event_id = f"sentry:{raw_event_id}"
    elif issue_id:
        digest = _canonical_body_hash(payload, raw_body)[:16]
        event_id = f"sentry:{issue_id}:{action or 'alert'}:{digest}"
    else:
        event_id = f"sentry:{_canonical_body_hash(payload, raw_body, now_ms)[:24]}"

    priority, severity = normalize_severity_and_priority(
        level,
        default_severity="error",
        default_priority="high",
        warning_is_high=False,
    )
    thread_id = f"sentry:{_slug(project, 'default')}:{_slug(issue_id, 'alert')}" if issue_id else f"sentry:{_slug(project, 'default')}"
    occurred_at = _parse_iso_ms(
        event_obj.get("timestamp") or error_obj.get("timestamp") or issue.get("lastSeen") or payload.get("timestamp"),
        now_ms,
    )

    lines = [f"**[Sentry][{severity.upper()}]** {f'[{project}] ' if project else ''}{title}"]
    if action:
        lines.append(f"- Action: {action}")
    if culprit:
        lines.append(f"- Culprit: `{culprit}`")
    if issue_id:
        lines.append(f"- Issue ID: `{issue_id}`")
    if url:
        lines.append(f"- URL: {url}")

    return [
        _build_inbox_event(
            event_id=event_id,
            event_type="webhook.sentry",
            text="\n".join(lines),
            thread_id=thread_id,
            sender_id="sentry",
            sender_name=f"Sentry ({project})" if project else "Sentry",
            sender_role="system",
            channel_id=f"sentry:{_slug(project, 'default')}",
            channel_name=f"Sentry: {project}" if project else "Sentry",
            is_thread_scoped=True,
            priority=priority,
            severity=severity,
            preset="sentry",
            url=url or None,
            occurred_at=occurred_at,
            meta={
                "project": project,
                "issueId": issue_id,
                "culprit": culprit,
                "level": level,
                "action": action,
            },
        )
    ]


def parse_alertmanager_payload(
    payload: Dict[str, Any],
    headers: Dict[str, str],
    raw_body: bytes,
    now_ms: int,
) -> List[Dict[str, Any]]:
    alerts = [a for a in _as_list(payload.get("alerts")) if isinstance(a, dict)]
    group_labels = _as_dict(payload.get("groupLabels"))
    common_labels = _as_dict(payload.get("commonLabels"))
    common_annotations = _as_dict(payload.get("commonAnnotations"))
    top_status = _first_str(payload, "status").lower() or "firing"
    receiver = _first_str(payload, "receiver")
    external_url = _first_str(payload, "externalURL")

    if not alerts:
        # Fallback if Alertmanager sent an empty alerts array.
        alertname = _first_str(group_labels, "alertname") or _first_str(common_labels, "alertname") or "Alertmanager"
        raw_sev = _first_str(common_labels, "severity", "priority")
        if top_status == "resolved":
            priority, severity = "normal", "resolved"
        else:
            priority, severity = normalize_severity_and_priority(
                raw_sev, default_severity="warning", default_priority="high", warning_is_high=True
            )
        digest = _canonical_body_hash(payload, raw_body, now_ms)[:24]
        return [
            _build_inbox_event(
                event_id=f"am:empty:{top_status}:{digest}",
                event_type="webhook.alertmanager",
                text=f"**[Alertmanager][{top_status.upper()}]** {alertname}",
                thread_id=f"alertmanager:{_slug(alertname, 'alert')}",
                sender_id="alertmanager",
                sender_name="Prometheus Alertmanager",
                sender_role="system",
                channel_id=f"alertmanager:{_slug(receiver, 'default')}",
                channel_name=f"Alertmanager ({receiver})" if receiver else "Prometheus Alertmanager",
                is_thread_scoped=True,
                priority=priority,
                severity=severity,
                preset="alertmanager",
                url=external_url or None,
                occurred_at=now_ms,
                meta={"status": top_status, "receiver": receiver, "alertname": alertname},
            )
        ]

    events: List[Dict[str, Any]] = []
    for idx, alert in enumerate(alerts):
        labels: Dict[str, Any] = {}
        labels.update(common_labels)
        labels.update(_as_dict(alert.get("labels")))

        annotations: Dict[str, Any] = {}
        annotations.update(common_annotations)
        annotations.update(_as_dict(alert.get("annotations")))

        status = (_first_str(alert, "status") or top_status or "firing").lower()
        alertname = _first_str(labels, "alertname") or _first_str(group_labels, "alertname") or f"Alert-{idx + 1}"
        fingerprint = _first_str(alert, "fingerprint")
        starts_at = _first_str(alert, "startsAt")
        ends_at = _first_str(alert, "endsAt")
        gen_url = _first_str(alert, "generatorURL") or external_url

        # Deterministic eventId keyed by fingerprint + status + startsAt
        fp_key = fingerprint or hashlib.sha256(
            json.dumps(labels, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        ).hexdigest()[:16]
        id_material = f"{fp_key}|{status}|{starts_at}"
        id_digest = hashlib.sha256(id_material.encode("utf-8")).hexdigest()[:24]
        event_id = f"am:{_slug(fp_key, 'fp', 48)}:{status}:{id_digest}"

        # Thread id keyed by alert fingerprint (or alertname fallback) so firing + resolved share one thread.
        thread_key = _slug(fingerprint, max_len=96) if fingerprint else _slug(alertname, "alert", max_len=96)
        thread_id = f"alertmanager:{thread_key}"

        raw_sev = _first_str(labels, "severity", "priority")
        if status == "resolved":
            priority = "normal"
            severity = "resolved"
        else:
            priority, severity = normalize_severity_and_priority(
                raw_sev,
                default_severity="warning",
                default_priority="high",
                warning_is_high=True,
            )

        occurred_at = _parse_iso_ms(ends_at if status == "resolved" else starts_at, now_ms)
        summary = _first_str(annotations, "summary", "title")
        description = _first_str(annotations, "description", "message")
        instance = _first_str(labels, "instance", "pod", "service", "job")

        lines = [f"**[{status.upper()}][{severity.upper()}]** {alertname}"]
        if summary:
            lines.append(summary)
        if description and description != summary:
            lines.append(description)
        label_pairs = [
            f"{k}={v}"
            for k, v in sorted(labels.items())
            if k not in ("alertname",) and _as_str(v)
        ]
        if label_pairs:
            lines.append("Labels: " + ", ".join(label_pairs[:12]))
        if starts_at:
            lines.append(f"StartsAt: {starts_at}")
        if status == "resolved" and ends_at and not ends_at.startswith("0001-"):
            lines.append(f"EndsAt: {ends_at}")
        if gen_url:
            lines.append(f"URL: {gen_url}")

        events.append(
            _build_inbox_event(
                event_id=event_id,
                event_type=f"webhook.alertmanager.{status}",
                text="\n".join(lines),
                thread_id=thread_id,
                sender_id="alertmanager",
                sender_name="Prometheus Alertmanager",
                sender_role="system",
                channel_id=f"alertmanager:{_slug(receiver or alertname, 'default')}",
                channel_name=f"Alertmanager ({receiver})" if receiver else "Prometheus Alertmanager",
                is_thread_scoped=True,
                priority=priority,
                severity=severity,
                preset="alertmanager",
                url=gen_url or None,
                occurred_at=occurred_at,
                meta={
                    "status": status,
                    "alertname": alertname,
                    "fingerprint": fingerprint,
                    "startsAt": starts_at,
                    "endsAt": ends_at,
                    "alertSeverity": raw_sev or severity,
                    "instance": instance,
                    "receiver": receiver,
                    "labels": labels,
                },
            )
        )
    return events


def parse_grafana_payload(
    payload: Dict[str, Any],
    headers: Dict[str, str],
    raw_body: bytes,
    now_ms: int,
) -> List[Dict[str, Any]]:
    rule_name = _first_str(payload, "ruleName", "title") or "Grafana Alert"
    state = (_first_str(payload, "state", "status") or "alerting").lower()
    message = _first_str(payload, "message")
    rule_url = _first_str(payload, "ruleUrl", "externalURL")
    rule_id = _first_str(payload, "ruleId")

    tags = _as_dict(payload.get("tags"))
    common_labels = _as_dict(payload.get("commonLabels"))
    raw_sev = _first_str(tags, "severity", "priority") or _first_str(common_labels, "severity", "priority")

    if state in ("ok", "resolved"):
        priority, severity = "normal", "resolved"
    elif state in ("alerting", "firing"):
        priority, severity = normalize_severity_and_priority(
            raw_sev or "alerting",
            default_severity="alerting",
            default_priority="high",
            warning_is_high=True,
        )
    else:
        priority, severity = normalize_severity_and_priority(
            raw_sev or state,
            default_severity=state,
            default_priority="normal",
            warning_is_high=True,
        )

    thread_key = _slug(rule_id, max_len=64) if rule_id else _slug(rule_name, "alert", max_len=96)
    thread_id = f"grafana:{thread_key}"
    digest = _canonical_body_hash(payload, raw_body, now_ms)[:24]
    event_id = f"grafana:{thread_key[:40]}:{state}:{digest}"

    lines = [f"**[Grafana][{state.upper()}]** {rule_name}"]
    if message:
        lines.append(message)
    matches = [m for m in _as_list(payload.get("evalMatches")) if isinstance(m, dict)]
    if matches:
        formatted = []
        for m in matches[:8]:
            metric = _first_str(m, "metric") or "value"
            val = m.get("value")
            formatted.append(f"{metric}={val}")
        lines.append("Metrics: " + ", ".join(formatted))
    if rule_url:
        lines.append(f"URL: {rule_url}")

    return [
        _build_inbox_event(
            event_id=event_id,
            event_type=f"webhook.grafana.{state}",
            text="\n".join(lines),
            thread_id=thread_id,
            sender_id="grafana",
            sender_name="Grafana",
            sender_role="system",
            channel_id="grafana",
            channel_name="Grafana Alerts",
            is_thread_scoped=True,
            priority=priority,
            severity=severity,
            preset="grafana",
            url=rule_url or None,
            occurred_at=now_ms,
            meta={
                "ruleName": rule_name,
                "ruleId": rule_id,
                "state": state,
                "ruleUrl": rule_url,
            },
        )
    ]


def parse_github_payload(
    payload: Dict[str, Any],
    headers: Dict[str, str],
    raw_body: bytes,
    now_ms: int,
) -> List[Dict[str, Any]]:
    gh_event = (headers.get("x-github-event") or "webhook").strip().lower()
    delivery_id = headers.get("x-github-delivery", "").strip()
    repo_obj = _as_dict(payload.get("repository"))
    repo = _first_str(repo_obj, "full_name", "name") or "unknown/repo"
    action = _first_str(payload, "action")
    sender_obj = _as_dict(payload.get("sender"))
    sender_login = _first_str(sender_obj, "login", "name") or "github"

    issue = _as_dict(payload.get("issue"))
    pr = _as_dict(payload.get("pull_request"))
    wf = _as_dict(payload.get("workflow_run"))
    comment = _as_dict(payload.get("comment"))
    release = _as_dict(payload.get("release"))

    priority = "normal"
    severity = "info"
    url = _first_str(repo_obj, "html_url")
    thread_id = f"github:{_slug(repo, 'repo')}:{_slug(gh_event, 'event')}"
    lines: List[str] = []

    if gh_event in ("issues", "issue_comment") and issue:
        num = _first_str(issue, "number")
        title = _first_str(issue, "title")
        url = _first_str(comment, "html_url") or _first_str(issue, "html_url") or url
        thread_id = f"github:{_slug(repo, 'repo')}:issue:{num or '0'}"
        lines.append(f"**[GitHub][{repo}]** Issue #{num} ({action or gh_event}): {title}")
        snippet = _first_str(comment, "body") or _first_str(issue, "body")
        if snippet:
            lines.append(snippet[:600])
    elif gh_event in ("pull_request", "pull_request_review", "pull_request_review_comment") and pr:
        num = _first_str(pr, "number")
        title = _first_str(pr, "title")
        url = _first_str(comment, "html_url") or _first_str(pr, "html_url") or url
        thread_id = f"github:{_slug(repo, 'repo')}:pr:{num or '0'}"
        lines.append(f"**[GitHub][{repo}]** PR #{num} ({action or gh_event}): {title}")
        snippet = _first_str(comment, "body") or _first_str(pr, "body")
        if snippet:
            lines.append(snippet[:600])
    elif gh_event == "workflow_run" and wf:
        wf_name = _first_str(wf, "name") or "workflow"
        status = _first_str(wf, "status")
        conclusion = _first_str(wf, "conclusion").lower()
        branch = _first_str(wf, "head_branch")
        url = _first_str(wf, "html_url") or url
        thread_id = f"github:{_slug(repo, 'repo')}:workflow:{_slug(wf_name, 'wf')}"
        if conclusion in ("failure", "timed_out", "action_required"):
            priority, severity = "high", "error"
        elif conclusion in ("cancelled", "stale"):
            priority, severity = "normal", "warning"
        elif conclusion == "success":
            priority, severity = "normal", "info"
        lines.append(
            f"**[GitHub][{repo}]** Workflow `{wf_name}` ({status or action}"
            + (f" / {conclusion}" if conclusion else "")
            + (f" on `{branch}`" if branch else "")
            + ")"
        )
    elif gh_event == "push":
        ref = _first_str(payload, "ref")
        commits = [c for c in _as_list(payload.get("commits")) if isinstance(c, dict)]
        url = _first_str(payload, "compare") or url
        thread_id = f"github:{_slug(repo, 'repo')}:push:{_slug(ref, 'ref')}"
        lines.append(f"**[GitHub][{repo}]** Push to `{ref}` by {sender_login} ({len(commits)} commit(s))")
        for c in commits[:5]:
            msg = _first_str(c, "message").splitlines()[0] if _first_str(c, "message") else ""
            sha = _first_str(c, "id")[:7]
            if msg:
                lines.append(f"- `{sha}` {msg}")
    elif gh_event == "release" and release:
        tag = _first_str(release, "tag_name")
        rel_name = _first_str(release, "name") or tag
        url = _first_str(release, "html_url") or url
        thread_id = f"github:{_slug(repo, 'repo')}:release:{_slug(tag or rel_name, 'rel')}"
        lines.append(f"**[GitHub][{repo}]** Release ({action or 'published'}): {rel_name}")
    else:
        lines.append(f"**[GitHub][{repo}]** Event `{gh_event}`" + (f" ({action})" if action else "") + f" by {sender_login}")

    if url:
        lines.append(f"URL: {url}")

    event_id = f"github:{delivery_id}" if delivery_id else f"github:{_canonical_body_hash(payload, raw_body, now_ms)[:24]}"
    return [
        _build_inbox_event(
            event_id=event_id,
            event_type=f"webhook.github.{gh_event}",
            text="\n".join(lines),
            thread_id=thread_id,
            sender_id=f"github:{sender_login}",
            sender_name=sender_login,
            sender_role="bot",
            channel_id=f"github:{_slug(repo, 'repo')}",
            channel_name=f"GitHub: {repo}",
            is_thread_scoped=True,
            priority=priority,
            severity=severity,
            preset="github",
            url=url or None,
            occurred_at=now_ms,
            meta={
                "githubEvent": gh_event,
                "action": action,
                "repository": repo,
                "deliveryId": delivery_id,
            },
        )
    ]


def parse_gitlab_payload(
    payload: Dict[str, Any],
    headers: Dict[str, str],
    raw_body: bytes,
    now_ms: int,
) -> List[Dict[str, Any]]:
    gl_event = headers.get("x-gitlab-event", "").strip()
    event_uuid = headers.get("x-gitlab-event-uuid", "").strip()
    obj_kind = _first_str(payload, "object_kind", "event_type").lower() or _slug(gl_event, "webhook")
    project_obj = _as_dict(payload.get("project"))
    project = _first_str(project_obj, "path_with_namespace", "name") or "unknown/project"
    user_obj = _as_dict(payload.get("user"))
    user_name = _first_str(user_obj, "username", "name") or _first_str(payload, "user_username", "user_name") or "gitlab"
    attrs = _as_dict(payload.get("object_attributes"))

    priority = "normal"
    severity = "info"
    url = _first_str(attrs, "url") or _first_str(project_obj, "web_url")
    thread_id = f"gitlab:{_slug(project, 'project')}:{_slug(obj_kind, 'event')}"
    lines: List[str] = []

    if obj_kind == "issue" and attrs:
        iid = _first_str(attrs, "iid", "id")
        title = _first_str(attrs, "title")
        action = _first_str(attrs, "action", "state")
        thread_id = f"gitlab:{_slug(project, 'project')}:issue:{iid or '0'}"
        lines.append(f"**[GitLab][{project}]** Issue #{iid} ({action or 'updated'}): {title}")
        desc = _first_str(attrs, "description")
        if desc:
            lines.append(desc[:600])
    elif obj_kind == "merge_request" and attrs:
        iid = _first_str(attrs, "iid", "id")
        title = _first_str(attrs, "title")
        action = _first_str(attrs, "action", "state")
        src = _first_str(attrs, "source_branch")
        dst = _first_str(attrs, "target_branch")
        thread_id = f"gitlab:{_slug(project, 'project')}:mr:{iid or '0'}"
        branch_info = f" ({src} -> {dst})" if src and dst else ""
        lines.append(f"**[GitLab][{project}]** MR !{iid} ({action or 'updated'}){branch_info}: {title}")
    elif obj_kind == "pipeline" and attrs:
        pid = _first_str(attrs, "id")
        status = _first_str(attrs, "status").lower()
        ref = _first_str(attrs, "ref")
        thread_id = f"gitlab:{_slug(project, 'project')}:pipeline:{_slug(ref or pid, 'pipeline')}"
        if status == "failed":
            priority, severity = "high", "error"
        elif status in ("canceled", "cancelled"):
            priority, severity = "normal", "warning"
        elif status == "success":
            priority, severity = "normal", "info"
        lines.append(f"**[GitLab][{project}]** Pipeline #{pid} on `{ref}`: **{status or 'unknown'}**")
    elif obj_kind in ("push", "tag_push"):
        ref = _first_str(payload, "ref")
        commits = [c for c in _as_list(payload.get("commits")) if isinstance(c, dict)]
        thread_id = f"gitlab:{_slug(project, 'project')}:push:{_slug(ref, 'ref')}"
        lines.append(f"**[GitLab][{project}]** Push to `{ref}` by {user_name} ({len(commits)} commit(s))")
        for c in commits[:5]:
            msg = _first_str(c, "title", "message").splitlines()[0] if _first_str(c, "title", "message") else ""
            sha = _first_str(c, "id")[:7]
            if msg:
                lines.append(f"- `{sha}` {msg}")
    elif obj_kind == "note" and attrs:
        note = _first_str(attrs, "note")
        noteable = _first_str(attrs, "noteable_type")
        lines.append(f"**[GitLab][{project}]** Comment on {noteable or 'item'} by {user_name}:")
        if note:
            lines.append(note[:600])
    else:
        lines.append(f"**[GitLab][{project}]** Event `{gl_event or obj_kind}` by {user_name}")

    if url:
        lines.append(f"URL: {url}")

    event_id = f"gitlab:{event_uuid}" if event_uuid else f"gitlab:{_canonical_body_hash(payload, raw_body, now_ms)[:24]}"
    return [
        _build_inbox_event(
            event_id=event_id,
            event_type=f"webhook.gitlab.{obj_kind}",
            text="\n".join(lines),
            thread_id=thread_id,
            sender_id=f"gitlab:{user_name}",
            sender_name=user_name,
            sender_role="bot",
            channel_id=f"gitlab:{_slug(project, 'project')}",
            channel_name=f"GitLab: {project}",
            is_thread_scoped=True,
            priority=priority,
            severity=severity,
            preset="gitlab",
            url=url or None,
            occurred_at=now_ms,
            meta={
                "gitlabEvent": gl_event,
                "objectKind": obj_kind,
                "project": project,
                "eventUuid": event_uuid,
            },
        )
    ]


def parse_generic_payload(
    payload: Any,
    headers: Dict[str, str],
    raw_body: bytes,
    now_ms: int,
) -> List[Dict[str, Any]]:
    content_type = headers.get("content-type", "")
    if isinstance(payload, dict):
        title = _first_str(payload, "title", "subject", "summary", "headline")
        body = _first_str(payload, "text", "message", "body", "description")
        if not body:
            content_val = payload.get("content")
            if isinstance(content_val, str):
                body = content_val.strip()
            elif isinstance(content_val, dict):
                body = _first_str(content_val, "text", "message", "body")

        if title and body:
            text = body if body.startswith(title) else f"**{title}**\n{body}"
        elif title:
            text = title
        elif body:
            text = body
        else:
            text = json.dumps(payload, ensure_ascii=False, sort_keys=True)[:4000]

        explicit_id = _first_str(payload, "eventId", "event_id", "id")
        occurred_at = _parse_iso_ms(payload.get("occurredAt") or payload.get("timestamp"), now_ms)
        if explicit_id:
            event_id = explicit_id[:256]
        else:
            event_id = f"webhook:{_canonical_body_hash(payload, raw_body, occurred_at)[:24]}"

        sender_raw = payload.get("sender")
        if isinstance(sender_raw, dict):
            sender_id = _first_str(sender_raw, "id", "name") or "webhook"
            sender_name = _first_str(sender_raw, "name", "id") or sender_id
        else:
            source_name = _first_str(payload, "sender", "source", "from", "author")
            sender_id = _slug(source_name, "webhook") if source_name else "webhook"
            sender_name = source_name or "Webhook"

        thread_id = (
            _first_str(payload, "threadId", "thread_id", "correlationId", "groupKey", "topic")
            or f"webhook:{_slug(sender_id, 'generic')}"
        )
        raw_prio = _first_str(payload, "priority")
        raw_sev = _first_str(payload, "severity", "level")
        if raw_prio and raw_prio.lower() in VALID_PRIORITIES:
            priority = raw_prio.lower()
            severity = raw_sev.lower() if raw_sev else ("info" if priority == "normal" else priority)
        else:
            priority, severity = normalize_severity_and_priority(
                raw_sev or raw_prio,
                default_severity="info",
                default_priority="normal",
                warning_is_high=False,
            )

        url = _first_str(payload, "url", "link", "href")
        bot_id = _first_str(payload, "botId", "bot_id") or None
        user_meta = _as_dict(payload.get("meta"))
        meta = dict(user_meta)
        if title:
            meta.setdefault("title", title)
        if content_type:
            meta.setdefault("contentType", content_type)

        return [
            _build_inbox_event(
                event_id=event_id,
                event_type=_first_str(payload, "type", "eventType") or "webhook.generic",
                text=text,
                thread_id=thread_id,
                sender_id=sender_id,
                sender_name=sender_name,
                sender_role="bot",
                channel_id="webhook:generic",
                channel_name="Webhook",
                is_thread_scoped=True,
                priority=priority,
                severity=severity,
                preset="generic",
                url=url or None,
                bot_id=bot_id,
                occurred_at=occurred_at,
                meta=meta,
            )
        ]

    # Plain text or non-dict JSON fallback
    text_body = raw_body.decode("utf-8", errors="replace").strip()
    if not text_body:
        text_body = "(empty webhook payload)"
    event_id = f"webhook:{_canonical_body_hash(None, raw_body, now_ms)[:24]}"
    return [
        _build_inbox_event(
            event_id=event_id,
            event_type="webhook.generic",
            text=text_body[:8000],
            thread_id="webhook:generic",
            sender_id="webhook",
            sender_name="Webhook",
            sender_role="bot",
            channel_id="webhook:generic",
            channel_name="Webhook",
            is_thread_scoped=False,
            priority="normal",
            severity="info",
            preset="generic",
            occurred_at=now_ms,
            meta={"contentType": content_type} if content_type else {},
        )
    ]


def parse_inbound_webhook(
    raw_body: bytes,
    headers: Dict[str, Any],
    *,
    preset: str = "auto",
    now_ms: Optional[int] = None,
) -> Tuple[str, List[Dict[str, Any]]]:
    """Parse an inbound HTTP webhook body into one or more YCP InboxEvents."""
    ts_ms = int(now_ms if now_ms is not None else time.time() * 1000)
    hdrs = _normalize_headers(headers)
    content_type = hdrs.get("content-type", "").lower()

    parsed_json: Any = None
    json_parse_error: Optional[Exception] = None
    body_text = raw_body.decode("utf-8", errors="replace").strip()
    looks_json = (
        "json" in content_type
        or body_text.startswith("{")
        or body_text.startswith("[")
    )
    if body_text and looks_json:
        try:
            parsed_json = json.loads(body_text)
        except Exception as exc:
            json_parse_error = exc

    effective = preset.strip().lower() if preset else "auto"
    media_type = content_type.split(";", 1)[0].strip()
    explicit_json_ct = media_type == "application/json" or media_type.endswith("+json")
    if effective == "auto":
        if explicit_json_ct and json_parse_error is not None:
            raise ValueError(f"Malformed JSON payload: {json_parse_error}")
        effective = detect_payload_preset(hdrs, parsed_json)

    if effective in ("sentry", "alertmanager", "grafana", "github", "gitlab"):
        if not isinstance(parsed_json, dict):
            detail = f": {json_parse_error}" if json_parse_error else ""
            raise ValueError(f"Preset '{effective}' requires a JSON object payload{detail}")
        if effective == "sentry":
            return effective, parse_sentry_payload(parsed_json, hdrs, raw_body, ts_ms)
        if effective == "alertmanager":
            return effective, parse_alertmanager_payload(parsed_json, hdrs, raw_body, ts_ms)
        if effective == "grafana":
            return effective, parse_grafana_payload(parsed_json, hdrs, raw_body, ts_ms)
        if effective == "github":
            return effective, parse_github_payload(parsed_json, hdrs, raw_body, ts_ms)
        if effective == "gitlab":
            return effective, parse_gitlab_payload(parsed_json, hdrs, raw_body, ts_ms)

    return "generic", parse_generic_payload(parsed_json, hdrs, raw_body, ts_ms)


# ---------- Runtime Counters ----------


class GatewayStats:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.inbound_requests = 0
        self.inbound_accepted = 0
        self.inbound_rejected_auth = 0
        self.inbound_rejected_size = 0
        self.inbound_rejected_origin = 0
        self.inbound_errors = 0
        self.outbound_sent = 0
        self.outbound_failed = 0
        self.last_inbound_at: Optional[int] = None
        self.last_outbound_at: Optional[int] = None

    def inc(self, field_name: str, delta: int = 1, *, mark_inbound: bool = False, mark_outbound: bool = False) -> None:
        now = int(time.time() * 1000)
        with self._lock:
            setattr(self, field_name, getattr(self, field_name) + delta)
            if mark_inbound:
                self.last_inbound_at = now
            if mark_outbound:
                self.last_outbound_at = now

    def snapshot(self) -> Dict[str, Any]:
        with self._lock:
            return {
                "inboundRequests": self.inbound_requests,
                "inboundAccepted": self.inbound_accepted,
                "inboundRejectedAuth": self.inbound_rejected_auth,
                "inboundRejectedSize": self.inbound_rejected_size,
                "inboundRejectedOrigin": self.inbound_rejected_origin,
                "inboundErrors": self.inbound_errors,
                "outboundSent": self.outbound_sent,
                "outboundFailed": self.outbound_failed,
                "lastInboundAt": self.last_inbound_at,
                "lastOutboundAt": self.last_outbound_at,
            }


STATS = GatewayStats()


# ---------- Inbound HTTP Server ----------


def _read_bounded_body(handler: BaseHTTPRequestHandler, max_bytes: int) -> bytes:
    """Read an HTTP request body strictly capped at max_bytes with RFC-compliant framing validation."""
    te_headers = handler.headers.get_all("Transfer-Encoding") or []
    cl_headers = handler.headers.get_all("Content-Length") or []

    if te_headers and cl_headers:
        raise _BadRequestBodyError("Conflicting Transfer-Encoding and Content-Length headers")

    if te_headers:
        codings = [
            part.strip().lower()
            for hdr in te_headers
            for part in str(hdr).split(",")
            if part.strip()
        ]
        if not codings:
            raise _BadRequestBodyError("Empty Transfer-Encoding header")
        if any(c != "chunked" for c in codings):
            raise _UnsupportedTransferEncodingError("Unsupported Transfer-Encoding; only 'chunked' is supported")
        if len(codings) != 1:
            raise _BadRequestBodyError("Duplicate Transfer-Encoding 'chunked' header")

        chunks: List[bytes] = []
        total = 0
        while True:
            size_line = handler.rfile.readline(MAX_CHUNK_LINE_BYTES + 1)
            if not size_line:
                raise _BadRequestBodyError("Malformed chunked encoding")
            if len(size_line) > MAX_CHUNK_LINE_BYTES:
                raise _PayloadTooLargeError("Chunk size line exceeds maximum length")
            if not size_line.endswith(b"\n"):
                raise _BadRequestBodyError("Malformed chunked encoding")
            size_token = size_line.split(b";", 1)[0].strip()
            if not _CHUNK_HEX_RE.fullmatch(size_token):
                raise _BadRequestBodyError("Invalid chunk size")
            chunk_len = int(size_token, 16)
            if chunk_len == 0:
                trailer_lines = 0
                while True:
                    trailer = handler.rfile.readline(MAX_CHUNK_LINE_BYTES + 1)
                    if not trailer:
                        raise _BadRequestBodyError("Unterminated chunked body")
                    if len(trailer) > MAX_CHUNK_LINE_BYTES:
                        raise _PayloadTooLargeError("Chunked trailer line exceeds maximum length")
                    if not trailer.endswith(b"\n"):
                        raise _BadRequestBodyError("Unterminated chunked trailer")
                    if trailer in (b"\r\n", b"\n"):
                        break
                    trailer_lines += 1
                    if trailer_lines > MAX_CHUNK_TRAILER_LINES:
                        raise _PayloadTooLargeError("Too many chunked trailer headers")
                break
            if total + chunk_len > max_bytes:
                raise _PayloadTooLargeError(f"Request body exceeds maximum size of {max_bytes} bytes")
            data = handler.rfile.read(chunk_len)
            if len(data) != chunk_len:
                raise _BadRequestBodyError("Truncated chunk body")
            crlf = handler.rfile.readline(4)
            if crlf not in (b"\r\n", b"\n"):
                raise _BadRequestBodyError("Missing chunk terminator")
            chunks.append(data)
            total += chunk_len
        return b"".join(chunks)

    if not cl_headers:
        raise _LengthRequiredError("Content-Length or Transfer-Encoding: chunked header is required")

    cl_values: List[int] = []
    for hdr in cl_headers:
        parts = [p.strip() for p in str(hdr).split(",")]
        if not parts:
            raise _BadRequestBodyError("Invalid Content-Length header")
        for part in parts:
            if not part or not _DIGITS_RE.fullmatch(part):
                raise _BadRequestBodyError("Invalid Content-Length header")
            cl_values.append(int(part, 10))
    if not cl_values or len(set(cl_values)) != 1:
        raise _BadRequestBodyError("Conflicting Content-Length headers")

    content_length = cl_values[0]
    if content_length > max_bytes:
        raise _PayloadTooLargeError(f"Request body exceeds maximum size of {max_bytes} bytes")
    if content_length == 0:
        return b""
    data = handler.rfile.read(content_length)
    if len(data) > max_bytes:
        raise _PayloadTooLargeError(f"Request body exceeds maximum size of {max_bytes} bytes")
    if len(data) != content_length:
        raise _BadRequestBodyError("Truncated request body")
    return data


async def _push_events_batched(
    push_fn: Callable[[List[Dict[str, Any]]], Any],
    events: List[Dict[str, Any]],
    *,
    batch_size: int = INBOX_PUSH_BATCH_SIZE,
) -> List[Any]:
    """Deliver events in sequential YCP-compliant batches (1..=50 events per inbox/push)."""
    if not events:
        return []
    step = max(1, int(batch_size))
    results: List[Any] = []
    for offset in range(0, len(events), step):
        results.append(await push_fn(events[offset : offset + step]))
    return results


def _normalize_endpoint_path(path: str) -> str:
    clean = path.split("?", 1)[0]
    if clean == "/":
        return "/"
    return clean.rstrip("/") or "/"


class _RequestTimeoutError(Exception):
    pass


class _DeadlineReader:
    """Wrap an HTTP rfile stream to enforce a strict total wall-clock read deadline (Slowloris guard)."""

    def __init__(self, raw_rfile: Any, sock: Any, deadline: float) -> None:
        self._rfile = raw_rfile
        self._sock = sock
        self._deadline = deadline
        self._buf = bytearray()

    def reset_deadline(self, deadline: float) -> None:
        self._deadline = deadline

    def _clamp(self) -> None:
        rem = self._deadline - time.monotonic()
        if rem <= 0:
            raise _RequestTimeoutError("Request read deadline exceeded")
        if self._sock is not None:
            with contextlib.suppress(Exception):
                self._sock.settimeout(max(0.01, rem))

    def _pull_chunk(self, max_bytes: int = 16384) -> bytes:
        self._clamp()
        want = max(1, min(16384, int(max_bytes)))
        try:
            chunk = self._rfile.read1(want) if hasattr(self._rfile, "read1") else self._rfile.read(want)
        except (TimeoutError, socket.timeout) as exc:
            raise _RequestTimeoutError("Request read deadline exceeded") from exc
        if time.monotonic() >= self._deadline:
            raise _RequestTimeoutError("Request read deadline exceeded")
        return chunk or b""

    def readline(self, size: int = -1) -> bytes:
        if size == 0:
            return b""
        limit = size if size > 0 else None
        while True:
            search_end = len(self._buf) if limit is None else min(len(self._buf), limit)
            nl_idx = self._buf.find(b"\n", 0, search_end)
            if nl_idx != -1:
                take = nl_idx + 1
                out = bytes(self._buf[:take])
                del self._buf[:take]
                return out
            if limit is not None and len(self._buf) >= limit:
                out = bytes(self._buf[:limit])
                del self._buf[:limit]
                return out
            chunk = self._pull_chunk(8192)
            if not chunk:
                out = bytes(self._buf)
                self._buf.clear()
                return out
            self._buf.extend(chunk)

    def read(self, size: int = -1) -> bytes:
        if size == 0:
            return b""
        if size < 0:
            while True:
                chunk = self._pull_chunk(16384)
                if not chunk:
                    break
                self._buf.extend(chunk)
            out = bytes(self._buf)
            self._buf.clear()
            return out
        while len(self._buf) < size:
            want = min(16384, size - len(self._buf))
            chunk = self._pull_chunk(want)
            if not chunk:
                break
            self._buf.extend(chunk)
        take = min(size, len(self._buf))
        out = bytes(self._buf[:take])
        del self._buf[:take]
        return out

    def close(self) -> None:
        with contextlib.suppress(Exception):
            self._rfile.close()

    def __getattr__(self, name: str) -> Any:
        return getattr(self._rfile, name)


class _PerIpRateLimiter:
    """Lightweight thread-safe per-IP sliding-window rate limiter with bounded IP table."""

    def __init__(
        self,
        *,
        max_requests: int = INBOUND_RATE_LIMIT_MAX_REQUESTS,
        window_sec: float = INBOUND_RATE_LIMIT_WINDOW_SEC,
        max_ips: int = 4096,
    ) -> None:
        self.max_requests = max(1, int(max_requests))
        self.window_sec = max(0.1, float(window_sec))
        self.max_ips = max(64, int(max_ips))
        self._lock = threading.Lock()
        self._windows: "OrderedDict[str, deque[float]]" = OrderedDict()

    def allow(self, client_ip: str, *, now: Optional[float] = None) -> Tuple[bool, int]:
        ts = time.monotonic() if now is None else float(now)
        cutoff = ts - self.window_sec
        key = (client_ip or "unknown").strip() or "unknown"
        with self._lock:
            dq = self._windows.get(key)
            if dq is None:
                dq = deque()
                self._windows[key] = dq
            else:
                self._windows.move_to_end(key)
            while dq and dq[0] <= cutoff:
                dq.popleft()
            if len(dq) >= self.max_requests:
                retry_after = max(1, int(math.ceil(dq[0] + self.window_sec - ts)))
                return False, retry_after
            dq.append(ts)
            while len(self._windows) > self.max_ips:
                self._windows.popitem(last=False)
            return True, 0


class _InboundThreadingHTTPServerV4(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True
    block_on_close = False
    timeout = 1.0
    _concurrency_sem: Optional[threading.BoundedSemaphore] = None
    _stats: Optional[GatewayStats] = None

    def process_request(self, request: Any, client_address: Any) -> None:
        sem = self._concurrency_sem
        if sem is not None and not sem.acquire(blocking=False):
            try:
                request.settimeout(1.0)
                body = b'{"ok":false,"error":"Too many concurrent webhook requests"}'
                resp = (
                    b"HTTP/1.1 503 Service Unavailable\r\n"
                    b"Content-Type: application/json; charset=utf-8\r\n"
                    b"Cache-Control: no-store\r\n"
                    b"Retry-After: 1\r\n"
                    b"Connection: close\r\n"
                    + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
                    + body
                )
                request.sendall(resp)
            except Exception:
                pass
            finally:
                self.shutdown_request(request)
            if self._stats is not None:
                self._stats.inc("inbound_errors")
            return
        try:
            super().process_request(request, client_address)
        except Exception:
            if sem is not None:
                sem.release()
            raise

    def process_request_thread(self, request: Any, client_address: Any) -> None:
        sem = self._concurrency_sem
        try:
            super().process_request_thread(request, client_address)
        finally:
            if sem is not None:
                sem.release()


class _InboundThreadingHTTPServerV6(_InboundThreadingHTTPServerV4):
    address_family = socket.AF_INET6


def _is_ipv6_bind_host(host: str) -> bool:
    clean = host.strip()
    if clean.startswith("[") and clean.endswith("]"):
        clean = clean[1:-1]
    try:
        return isinstance(ipaddress.ip_address(clean), ipaddress.IPv6Address)
    except ValueError:
        return False


class InboundWebhookServer:
    """Threaded HTTP listener receiving webhooks and forwarding parsed InboxEvents onto the asyncio event loop."""

    def __init__(
        self,
        *,
        host: str,
        port: int,
        path: str,
        secret: str,
        payload_preset: str,
        max_body_bytes: int,
        push_events_fn: Callable[[List[Dict[str, Any]]], Any],
        stats: Optional[GatewayStats] = None,
        max_concurrent_requests: int = INBOUND_MAX_CONCURRENT_REQUESTS,
        request_deadline_sec: float = INBOUND_REQUEST_DEADLINE_SEC,
        rate_limit_max_requests: int = INBOUND_RATE_LIMIT_MAX_REQUESTS,
        rate_limit_window_sec: float = INBOUND_RATE_LIMIT_WINDOW_SEC,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.port = port
        self.path = _normalize_endpoint_path(path)
        self.secret = secret
        self.payload_preset = payload_preset
        self.max_body_bytes = max(MIN_BODY_BYTES, min(MAX_BODY_BYTES_CAP, max_body_bytes))
        self.max_concurrent_requests = max(1, int(max_concurrent_requests))
        self.request_deadline_sec = max(0.05, min(INBOUND_REQUEST_DEADLINE_SEC, float(request_deadline_sec)))
        self._rate_limiter = _PerIpRateLimiter(
            max_requests=rate_limit_max_requests,
            window_sec=rate_limit_window_sec,
        )
        self._push_events_fn = push_events_fn
        self._stats = stats or STATS
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._httpd: Optional[ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None
        self._lock = threading.Lock()
        self._futures_lock = threading.Lock()
        self._active_futures: Set[ConcurrentFuture[Any]] = set()
        self._closing = False

    @property
    def running(self) -> bool:
        return self._httpd is not None and not self._closing

    def bind_loop(self, loop: asyncio.AbstractEventLoop) -> None:
        self._loop = loop

    def start(self, loop: asyncio.AbstractEventLoop) -> int:
        with self._lock:
            if self._httpd is not None:
                self._loop = loop
                return self.port
            self._loop = loop
            with self._futures_lock:
                self._closing = False

            parent = self

            class _WebhookHandler(BaseHTTPRequestHandler):
                timeout = parent.request_deadline_sec

                def setup(self) -> None:
                    super().setup()
                    self.request_version = self.protocol_version
                    self.requestline = ""
                    self._deadline_reader = _DeadlineReader(
                        self.rfile,
                        self.connection,
                        time.monotonic() + parent.request_deadline_sec,
                    )
                    self.rfile = self._deadline_reader  # type: ignore[assignment]

                def handle_one_request(self) -> None:
                    if hasattr(self, "_deadline_reader"):
                        self._deadline_reader.reset_deadline(time.monotonic() + parent.request_deadline_sec)
                    try:
                        super().handle_one_request()
                    except _RequestTimeoutError:
                        self.close_connection = True
                        if not hasattr(self, "request_version"):
                            self.request_version = self.protocol_version
                        if not hasattr(self, "requestline"):
                            self.requestline = ""
                        parent._stats.inc("inbound_errors")
                        with contextlib.suppress(Exception):
                            self._send_json(
                                408,
                                {"ok": False, "error": "Request read deadline exceeded"},
                                {"Connection": "close"},
                            )

                def log_message(self, fmt: str, *args: Any) -> None:
                    return  # Never write to stdout/stderr noise per request

                def _send_json(self, code: int, payload: Dict[str, Any], extra_headers: Optional[Dict[str, str]] = None) -> None:
                    raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
                    self.send_response(code)
                    self.send_header("Content-Type", "application/json; charset=utf-8")
                    self.send_header("Cache-Control", "no-store")
                    self.send_header("Content-Length", str(len(raw)))
                    if extra_headers:
                        for k, v in extra_headers.items():
                            self.send_header(k, v)
                    self.end_headers()
                    self.wfile.write(raw)

                def _reject_browser_origin(self) -> bool:
                    if "Origin" in self.headers or str(self.headers.get("Sec-Fetch-Site") or "").lower() == "cross-site":
                        parent._stats.inc("inbound_rejected_origin")
                        self._send_json(403, {"ok": False, "error": "Forbidden: browser cross-origin requests are not allowed"})
                        return True
                    return False

                def do_OPTIONS(self) -> None:
                    parent._stats.inc("inbound_rejected_origin")
                    self._send_json(403, {"ok": False, "error": "Forbidden: CORS preflight is not allowed"})

                def do_GET(self) -> None:
                    if self._reject_browser_origin():
                        return
                    req_path = _normalize_endpoint_path(self.path)
                    if req_path in ("/health", "/healthz"):
                        self._send_json(200, {"ok": True})
                        return
                    if req_path == parent.path:
                        self._send_json(405, {"ok": False, "error": "Method not allowed; use POST"}, {"Allow": "POST"})
                        return
                    self._send_json(404, {"ok": False, "error": "Not found"})

                def do_POST(self) -> None:
                    parent._stats.inc("inbound_requests")
                    client_ip = self.client_address[0] if self.client_address else "unknown"
                    allowed, retry_after = parent._rate_limiter.allow(str(client_ip))
                    if not allowed:
                        self.close_connection = True
                        parent._stats.inc("inbound_errors")
                        self._send_json(
                            429,
                            {"ok": False, "error": "Rate limit exceeded"},
                            {"Retry-After": str(retry_after), "Connection": "close"},
                        )
                        return
                    if self._reject_browser_origin():
                        return
                    req_path = _normalize_endpoint_path(self.path)
                    if req_path != parent.path:
                        self._send_json(404, {"ok": False, "error": "Not found"})
                        return

                    try:
                        raw_body = _read_bounded_body(self, parent.max_body_bytes)
                    except _RequestTimeoutError as exc:
                        self.close_connection = True
                        parent._stats.inc("inbound_errors")
                        self._send_json(408, {"ok": False, "error": str(exc)}, {"Connection": "close"})
                        return
                    except _PayloadTooLargeError as exc:
                        self.close_connection = True
                        parent._stats.inc("inbound_rejected_size")
                        self._send_json(413, {"ok": False, "error": str(exc)}, {"Connection": "close"})
                        return
                    except _LengthRequiredError as exc:
                        self.close_connection = True
                        parent._stats.inc("inbound_errors")
                        self._send_json(411, {"ok": False, "error": str(exc)}, {"Connection": "close"})
                        return
                    except _UnsupportedTransferEncodingError as exc:
                        self.close_connection = True
                        parent._stats.inc("inbound_errors")
                        self._send_json(501, {"ok": False, "error": str(exc)}, {"Connection": "close"})
                        return
                    except _BadRequestBodyError as exc:
                        self.close_connection = True
                        parent._stats.inc("inbound_errors")
                        self._send_json(400, {"ok": False, "error": str(exc)}, {"Connection": "close"})
                        return
                    except Exception:
                        self.close_connection = True
                        parent._stats.inc("inbound_errors")
                        self._send_json(400, {"ok": False, "error": "Failed to read request body"}, {"Connection": "close"})
                        return

                    hdr_dict = {k: v for k, v in self.headers.items()}
                    if parent.secret and not verify_inbound_auth(hdr_dict, raw_body, parent.secret):
                        parent._stats.inc("inbound_rejected_auth")
                        self._send_json(401, {"ok": False, "error": "Unauthorized"})
                        return

                    try:
                        used_preset, events = parse_inbound_webhook(
                            raw_body,
                            hdr_dict,
                            preset=parent.payload_preset,
                        )
                    except ValueError as exc:
                        parent._stats.inc("inbound_errors")
                        self._send_json(400, {"ok": False, "error": str(exc)})
                        return

                    loop_ref = parent._loop
                    if loop_ref is None or loop_ref.is_closed():
                        parent._stats.inc("inbound_errors")
                        self._send_json(503, {"ok": False, "error": "Connector event loop is not ready"})
                        return

                    fut: Optional[ConcurrentFuture[Any]] = None
                    try:
                        num_batches = max(1, (len(events) + INBOX_PUSH_BATCH_SIZE - 1) // INBOX_PUSH_BATCH_SIZE)
                        push_timeout = min(60.0, max(INBOUND_PUSH_TIMEOUT_SEC, 5.0 * num_batches))
                        with parent._futures_lock:
                            if parent._closing:
                                self._send_json(503, {"ok": False, "error": "Webhook listener is shutting down"})
                                return
                            fut = asyncio.run_coroutine_threadsafe(
                                _push_events_batched(parent._push_events_fn, events),
                                loop_ref,
                            )
                            parent._active_futures.add(fut)
                        fut.result(timeout=push_timeout)
                    except (ConcurrentTimeoutError, TimeoutError):
                        if fut is not None:
                            fut.cancel()
                        parent._stats.inc("inbound_errors")
                        self._send_json(504, {"ok": False, "error": "Timed out forwarding event to YCP gateway"})
                        return
                    except Exception as exc:
                        parent._stats.inc("inbound_errors")
                        msg = str(exc)
                        code = 503 if "not connected" in msg.lower() else 502
                        self._send_json(code, {"ok": False, "error": "Failed to forward event to YCP gateway"})
                        return
                    finally:
                        if fut is not None:
                            if not fut.done():
                                fut.cancel()
                            with parent._futures_lock:
                                parent._active_futures.discard(fut)

                    parent._stats.inc("inbound_accepted", len(events), mark_inbound=True)
                    self._send_json(
                        200,
                        {
                            "ok": True,
                            "preset": used_preset,
                            "accepted": len(events),
                            "eventIds": [ev["eventId"] for ev in events],
                        },
                    )

            bind_host = self.host[1:-1] if (self.host.startswith("[") and self.host.endswith("]")) else self.host
            srv_cls = _InboundThreadingHTTPServerV6 if _is_ipv6_bind_host(bind_host) else _InboundThreadingHTTPServerV4
            httpd = srv_cls((bind_host, self.requested_port), _WebhookHandler)
            httpd._concurrency_sem = threading.BoundedSemaphore(self.max_concurrent_requests)
            httpd._stats = self._stats
            httpd.socket.settimeout(1.0)
            self._httpd = httpd
            self.port = int(httpd.server_address[1])
            self._thread = threading.Thread(
                target=httpd.serve_forever,
                kwargs={"poll_interval": 0.2},
                name="webhook-inbound-http",
                daemon=True,
            )
            self._thread.start()
            return self.port

    def stop(self) -> None:
        with self._futures_lock:
            self._closing = True
            futs = list(self._active_futures)
            self._active_futures.clear()
        for fut in futs:
            with contextlib.suppress(Exception):
                fut.cancel()
        with self._lock:
            httpd = self._httpd
            self._httpd = None
            thread = self._thread
            self._thread = None
        if httpd is not None:
            with contextlib.suppress(Exception):
                httpd.shutdown()
            with contextlib.suppress(Exception):
                httpd.server_close()
        if thread is not None and thread.is_alive():
            thread.join(timeout=2.0)


# ---------- Outbound Delivery ----------


def _safe_header_value(value: str) -> str:
    """Format a single-line HTTP header value free of control characters, using unfolded RFC 2047 for non-latin1."""
    cleaned = "".join(" " if (ord(ch) < 0x20 or ord(ch) == 0x7F) else ch for ch in value).strip()
    if not cleaned:
        return ""
    try:
        cleaned.encode("latin-1")
        return cleaned
    except UnicodeEncodeError:
        encoded = base64.b64encode(cleaned.encode("utf-8")).decode("ascii")
        return f"=?utf-8?b?{encoded}?="


def _parse_retry_after(raw: Optional[str], *, now: Optional[float] = None) -> Optional[int]:
    if not raw or not isinstance(raw, str):
        return None
    val = raw.strip()
    if not val:
        return None
    try:
        num = float(val)
        if math.isfinite(num):
            return max(1, min(3600, int(num)))
        return None
    except (ValueError, OverflowError):
        pass
    try:
        dt = email.utils.parsedate_to_datetime(val)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        ref = now if now is not None else time.time()
        delta_f = dt.timestamp() - ref
        if not math.isfinite(delta_f):
            return None
        delta = int(math.ceil(delta_f))
        return max(1, min(3600, delta))
    except Exception:
        return None


def _ntfy_priority(raw: str) -> str:
    low = raw.strip().lower()
    if low in ("urgent", "max", "5", "critical", "fatal"):
        return "urgent"
    if low in ("high", "4", "error"):
        return "high"
    if low in ("low", "2"):
        return "low"
    if low in ("min", "1"):
        return "min"
    return "default"


def _assert_valid_outbound_secret(secret: str, *, for_bearer: bool) -> None:
    if not secret:
        return
    if _has_control_chars(secret):
        raise OutboxError("Invalid outboundSecret: control characters are not allowed", disposition="permanent")
    if for_bearer:
        try:
            secret.encode("latin-1")
        except UnicodeEncodeError as exc:
            raise OutboxError(
                "Invalid outboundSecret: Bearer token must be latin-1 encodable",
                disposition="permanent",
            ) from exc


def build_outbound_request(
    *,
    preset: str,
    url: str,
    text: str,
    title: str = "",
    action: str = "send",
    bot: Optional[Dict[str, Any]] = None,
    target: Optional[Dict[str, Any]] = None,
    meta: Optional[Dict[str, Any]] = None,
    outbox_id: str = "",
    idempotency_key: str = "",
    secret: str = "",
    extra_headers: Optional[Dict[str, str]] = None,
    priority: str = "",
    raw_json_payload: Optional[Dict[str, Any]] = None,
    now_ts: Optional[float] = None,
) -> Tuple[str, bytes, Dict[str, str]]:
    """Format outbound HTTP request (url, body_bytes, headers) for the selected preset."""
    ts = now_ts if now_ts is not None else time.time()
    headers: Dict[str, str] = {"User-Agent": "YiConsole-Webhook/1.0"}
    if extra_headers:
        headers.update(extra_headers)
    has_auth_hdr = any(k.lower() == "authorization" for k in headers)
    eff_preset = (preset or "generic_json").strip().lower()

    if raw_json_payload is not None:
        headers.setdefault("Content-Type", "application/json; charset=utf-8")
        # Only attach Bearer auth when the configured preset uses Bearer tokens (never leak HMAC signing keys).
        if secret and not has_auth_hdr and eff_preset in BEARER_AUTH_OUTBOUND_PRESETS:
            _assert_valid_outbound_secret(secret, for_bearer=True)
            headers["Authorization"] = f"Bearer {secret}"
        return url, json.dumps(raw_json_payload, ensure_ascii=False).encode("utf-8"), headers

    eff_title = title.strip() or f"{_as_str(_as_dict(bot).get('name')) or 'Yi Console'} ({action})"

    if eff_preset == "generic_json":
        headers["Content-Type"] = "application/json; charset=utf-8"
        if secret and not has_auth_hdr:
            _assert_valid_outbound_secret(secret, for_bearer=True)
            headers["Authorization"] = f"Bearer {secret}"
        out_meta = dict(meta or {})
        if title.strip():
            out_meta.setdefault("title", title.strip())
        if priority.strip():
            out_meta.setdefault("priority", priority.strip())
        body_obj = {
            "action": action,
            "bot": bot or {},
            "text": text,
            "target": target or {},
            "meta": out_meta,
            "outboxId": outbox_id,
            "idempotencyKey": idempotency_key,
        }
        return url, json.dumps(body_obj, ensure_ascii=False).encode("utf-8"), headers

    if eff_preset == "feishu_webhook":
        headers["Content-Type"] = "application/json; charset=utf-8"
        body_obj = {
            "msg_type": "text",
            "content": {"text": text},
        }
        if secret:
            _assert_valid_outbound_secret(secret, for_bearer=False)
            timestamp = str(int(ts))
            string_to_sign = f"{timestamp}\n{secret}"
            digest = hmac.new(string_to_sign.encode("utf-8"), b"", digestmod=hashlib.sha256).digest()
            body_obj["timestamp"] = timestamp
            body_obj["sign"] = base64.b64encode(digest).decode("ascii")
        return url, json.dumps(body_obj, ensure_ascii=False).encode("utf-8"), headers

    if eff_preset == "wecom_webhook":
        headers["Content-Type"] = "application/json; charset=utf-8"
        body_obj = {
            "msgtype": "markdown",
            "markdown": {"content": text},
        }
        return url, json.dumps(body_obj, ensure_ascii=False).encode("utf-8"), headers

    if eff_preset == "dingtalk_webhook":
        headers["Content-Type"] = "application/json; charset=utf-8"
        final_url = url
        if secret:
            _assert_valid_outbound_secret(secret, for_bearer=False)
            timestamp = str(int(ts * 1000))
            string_to_sign = f"{timestamp}\n{secret}"
            digest = hmac.new(secret.encode("utf-8"), string_to_sign.encode("utf-8"), digestmod=hashlib.sha256).digest()
            sign_b64 = base64.b64encode(digest).decode("ascii")
            parsed = urllib.parse.urlsplit(url)
            pairs = [
                (k, v)
                for k, v in urllib.parse.parse_qsl(parsed.query, keep_blank_values=True)
                if k not in ("timestamp", "sign")
            ]
            pairs.append(("timestamp", timestamp))
            pairs.append(("sign", sign_b64))
            final_url = urllib.parse.urlunsplit(
                (parsed.scheme, parsed.netloc, parsed.path, urllib.parse.urlencode(pairs), parsed.fragment)
            )
        body_obj = {
            "msgtype": "markdown",
            "markdown": {"title": eff_title, "text": text},
        }
        return final_url, json.dumps(body_obj, ensure_ascii=False).encode("utf-8"), headers

    if eff_preset == "slack_webhook":
        headers["Content-Type"] = "application/json; charset=utf-8"
        body_obj = {"text": text}
        return url, json.dumps(body_obj, ensure_ascii=False).encode("utf-8"), headers

    if eff_preset == "bark":
        headers["Content-Type"] = "application/json; charset=utf-8"
        body_obj = {"title": eff_title, "body": text}
        if secret:
            _assert_valid_outbound_secret(secret, for_bearer=not has_auth_hdr)
            if not has_auth_hdr:
                headers["Authorization"] = f"Bearer {secret}"
            parsed_path = urllib.parse.urlsplit(url).path.rstrip("/")
            if parsed_path in ("", "/push"):
                body_obj["device_key"] = secret
        return url, json.dumps(body_obj, ensure_ascii=False).encode("utf-8"), headers

    if eff_preset == "ntfy":
        headers["Content-Type"] = "text/plain; charset=utf-8"
        headers["Title"] = _safe_header_value(eff_title)
        headers["Priority"] = _ntfy_priority(priority or _as_str(_as_dict(meta).get("priority")))
        if secret and not has_auth_hdr:
            _assert_valid_outbound_secret(secret, for_bearer=True)
            headers["Authorization"] = f"Bearer {secret}"
        return url, text.encode("utf-8"), headers

    raise OutboxError(f"Unsupported outbound preset: {eff_preset!r}", disposition="permanent")


def send_outbound_http_sync(
    *,
    url: str,
    body: bytes,
    headers: Dict[str, str],
    allow_private: bool = False,
    timeout: float = OUTBOUND_TIMEOUT_SEC,
    secrets_to_scrub: Sequence[str] = (),
) -> Tuple[int, str, Dict[str, str]]:
    """Perform a single SSRF-protected, no-redirect HTTP POST and raise typed OutboxError on failure."""
    try:
        validate_outbound_url(url, allow_private=allow_private)
    except SsrfBlockedError as exc:
        raise OutboxError(redact_secrets(str(exc), secrets_to_scrub), disposition="permanent") from exc

    opener = _build_safe_opener(allow_private=allow_private)

    try:
        req = urllib.request.Request(url, data=body, headers=headers, method="POST")
        with opener.open(req, timeout=timeout) as resp:
            status = int(getattr(resp, "status", 200))
            raw_resp = resp.read(MAX_OUTBOUND_RESPONSE_BYTES + 1)
            resp_text = raw_resp[:MAX_OUTBOUND_RESPONSE_BYTES].decode("utf-8", errors="replace")
            resp_headers = {k.lower(): v for k, v in resp.headers.items()} if resp.headers else {}
            if 300 <= status < 400:
                raise OutboxError(f"Outbound HTTP redirect ({status}) is not allowed", disposition="permanent")
            return status, resp_text, resp_headers
    except OutboxError:
        raise
    except urllib.error.HTTPError as exc:
        try:
            code = int(exc.code)
            err_body = ""
            try:
                if exc.fp is not None:
                    err_body = exc.fp.read(4096).decode("utf-8", errors="replace").strip()
            except Exception:
                err_body = ""
            snippet = redact_secrets(err_body[:300] or str(exc.reason or ""), secrets_to_scrub)
            if code == 429:
                retry_after_hdr = exc.headers.get("Retry-After") if exc.headers else None
                retry_after = _parse_retry_after(retry_after_hdr)
                raise OutboxError(
                    f"Outbound webhook rate limited (HTTP 429): {snippet}",
                    disposition="retryable",
                    retry_after_sec=retry_after,
                ) from exc
            if code == 408 or 500 <= code <= 599:
                raise OutboxError(
                    f"Outbound webhook server error (HTTP {code}): {snippet}",
                    disposition="retryable",
                ) from exc
            if 300 <= code < 400:
                raise OutboxError(
                    f"Outbound HTTP redirect ({code}) is not allowed",
                    disposition="permanent",
                ) from exc
            raise OutboxError(
                f"Outbound webhook rejected request (HTTP {code}): {snippet}",
                disposition="permanent",
            ) from exc
        finally:
            with contextlib.suppress(Exception):
                exc.close()
    except urllib.error.URLError as exc:
        reason = exc.reason
        if isinstance(reason, SsrfBlockedError):
            raise OutboxError(redact_secrets(str(reason), secrets_to_scrub), disposition="permanent") from exc
        safe_reason = redact_secrets(str(reason), secrets_to_scrub)
        raise OutboxError(f"Outbound webhook network error: {safe_reason}", disposition="retryable") from exc
    except SsrfBlockedError as exc:
        raise OutboxError(redact_secrets(str(exc), secrets_to_scrub), disposition="permanent") from exc
    except (ValueError, UnicodeError, http.client.InvalidURL) as exc:
        raise OutboxError(
            redact_secrets(f"Invalid outbound HTTP request: {exc}", secrets_to_scrub),
            disposition="permanent",
        ) from exc
    except (TimeoutError, socket.timeout) as exc:
        raise OutboxError(f"Outbound webhook timed out after {timeout}s", disposition="retryable") from exc
    except (OSError, http.client.HTTPException) as exc:
        safe_err = redact_secrets(str(exc), secrets_to_scrub)
        raise OutboxError(f"Outbound webhook transport error: {safe_err}", disposition="retryable") from exc


async def deliver_outbound(
    *,
    cfg: WebhookConfig,
    text: str = "",
    title: str = "",
    action: str = "send",
    bot: Optional[Dict[str, Any]] = None,
    target: Optional[Dict[str, Any]] = None,
    meta: Optional[Dict[str, Any]] = None,
    outbox_id: str = "",
    idempotency_key: str = "",
    url_override: Optional[str] = None,
    preset_override: Optional[str] = None,
    priority: str = "",
    raw_json_payload: Optional[Dict[str, Any]] = None,
    now_ts: Optional[float] = None,
) -> Tuple[int, str, str]:
    """Build and send an outbound webhook request, returning (http_status, preset_used, external_id)."""
    explicit_url = (url_override or "").strip()
    target_url = explicit_url or cfg.outbound_url
    if not target_url:
        raise OutboxError("No outboundUrl configured", disposition="permanent")

    # Never forward configured outboundSecret or custom headers to an overridden third-party URL,
    # and never repurpose an HMAC signing secret (Feishu/DingTalk) as a plaintext Bearer token.
    same_as_configured = (not explicit_url) or (explicit_url == cfg.outbound_url)
    cfg_preset = (cfg.outbound_preset or "generic_json").strip().lower()
    use_preset = (preset_override or cfg_preset).strip().lower()
    if raw_json_payload is None and use_preset not in VALID_OUTBOUND_PRESETS:
        raise OutboxError(f"Unsupported outbound preset: {use_preset!r}", disposition="permanent")

    if not same_as_configured:
        use_secret = ""
        use_headers: Dict[str, str] = {}
    else:
        use_headers = cfg.outbound_headers
        if raw_json_payload is not None:
            use_secret = cfg.outbound_secret if cfg_preset in BEARER_AUTH_OUTBOUND_PRESETS else ""
        elif use_preset == cfg_preset or (
            use_preset in BEARER_AUTH_OUTBOUND_PRESETS and cfg_preset in BEARER_AUTH_OUTBOUND_PRESETS
        ):
            use_secret = cfg.outbound_secret
        else:
            use_secret = ""

    scrub_list = [s for s in (cfg.inbound_secret, cfg.outbound_secret) if s]
    try:
        final_url, body_bytes, req_headers = build_outbound_request(
            preset=use_preset,
            url=target_url,
            text=text,
            title=title,
            action=action,
            bot=bot,
            target=target,
            meta=meta,
            outbox_id=outbox_id,
            idempotency_key=idempotency_key,
            secret=use_secret,
            extra_headers=use_headers,
            priority=priority,
            raw_json_payload=raw_json_payload,
            now_ts=now_ts,
        )
        status, _resp_text, resp_headers = await asyncio.to_thread(
            send_outbound_http_sync,
            url=final_url,
            body=body_bytes,
            headers=req_headers,
            allow_private=cfg.allow_private_outbound,
            timeout=OUTBOUND_TIMEOUT_SEC,
            secrets_to_scrub=scrub_list,
        )
    except Exception:
        STATS.inc("outbound_failed")
        raise

    STATS.inc("outbound_sent", mark_outbound=True)
    req_id = resp_headers.get("x-request-id") or resp_headers.get("x-delivery-id") or ""
    ext_id = req_id[:128] if req_id else f"wh_{outbox_id or int(time.time() * 1000)}"
    return status, ("raw_json" if raw_json_payload is not None else use_preset), ext_id


# ---------- YCP Handlers & MCP Tools ----------


_inbound_server: Optional[InboundWebhookServer] = None


def _stop_inbound_server() -> None:
    global _inbound_server
    srv = _inbound_server
    _inbound_server = None
    if srv is not None:
        srv.stop()


@conn.on_shutdown
async def on_shutdown() -> None:
    await asyncio.to_thread(_stop_inbound_server)


@conn.on_ready
async def on_ready() -> None:
    global _inbound_server
    cfg = load_config()
    loop = asyncio.get_running_loop()

    parts: List[str] = []
    if cfg.listen_enabled:
        if _inbound_server is not None and _inbound_server.running:
            _inbound_server.bind_loop(loop)
            parts.append(f"listening on {cfg.listen_host}:{_inbound_server.port}{cfg.listen_path}")
        else:
            srv = InboundWebhookServer(
                host=cfg.listen_host,
                port=cfg.listen_port,
                path=cfg.listen_path,
                secret=cfg.inbound_secret,
                payload_preset=cfg.payload_preset,
                max_body_bytes=cfg.max_body_bytes,
                push_events_fn=conn.push_events,
                stats=STATS,
            )
            try:
                bound_port = srv.start(loop)
                _inbound_server = srv
                parts.append(f"listening on {cfg.listen_host}:{bound_port}{cfg.listen_path}")
            except OSError as exc:
                safe_err = redact_secrets(str(exc), [cfg.inbound_secret, cfg.outbound_secret])
                sys.stderr.write(f"[webhook] failed to start inbound listener on {cfg.listen_host}:{cfg.listen_port}: {safe_err}\n")
                sys.stderr.flush()
                await conn.report_status("error", f"Inbound listener bind failed: {safe_err}")
                return

    if cfg.outbound_url:
        parts.append(f"outbound={cfg.outbound_preset}")

    if not parts:
        await conn.report_status("degraded", "Neither inbound listener nor outboundUrl is configured")
        return

    await conn.report_status("ok", "Webhook gateway ready (" + ", ".join(parts) + ")", metrics=STATS.snapshot())


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> str:
    cfg = load_config()
    payload = _as_dict(env.get("payload"))
    text = _as_str(payload.get("text"))
    meta = _as_dict(payload.get("meta"))
    bot = _as_dict(env.get("bot"))
    target = _as_dict(env.get("target"))
    action = _as_str(env.get("action"), "send")
    outbox_id = _as_str(env.get("outboxId"))
    idempotency_key = _as_str(env.get("idempotencyKey"))
    title = _as_str(meta.get("title"))
    priority = _as_str(meta.get("priority"))

    _status, _preset, ext_id = await deliver_outbound(
        cfg=cfg,
        text=text,
        title=title,
        action=action,
        bot=bot,
        target=target,
        meta=meta,
        outbox_id=outbox_id,
        idempotency_key=idempotency_key,
        priority=priority,
    )
    return ext_id


@conn.mcp_tool(
    name="webhook_status",
    domain="webhook",
    description="Return inbound listener state, path, counters, and outbound configuration flags (never exposes secrets).",
    read_only=True,
    destructive=False,
    input_schema={"type": "object", "properties": {}},
)
async def tool_webhook_status(_inp: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_config()
    srv = _inbound_server
    return {
        "ok": True,
        "listener": {
            "enabled": cfg.listen_enabled,
            "running": bool(srv and srv.running),
            "host": cfg.listen_host,
            "port": srv.port if (srv and srv.running) else cfg.listen_port,
            "path": cfg.listen_path,
            "payloadPreset": cfg.payload_preset,
            "maxBodyBytes": cfg.max_body_bytes,
            "authConfigured": bool(cfg.inbound_secret),
        },
        "outbound": {
            "configured": bool(cfg.outbound_url),
            "targetOrigin": safe_url_origin(cfg.outbound_url),
            "preset": cfg.outbound_preset,
            "secretConfigured": bool(cfg.outbound_secret),
            "extraHeaderCount": len(cfg.outbound_headers),
            "allowPrivateOutbound": cfg.allow_private_outbound,
        },
        "counters": STATS.snapshot(),
        "bindings": len(conn.bindings),
    }


@conn.mcp_tool(
    name="webhook_send",
    domain="webhook",
    description="Send a text or raw JSON message to the configured outboundUrl or an explicit URL (subject to SSRF and no-redirect protection).",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "text": {"type": "string", "description": "Message text to deliver using the selected preset."},
            "title": {"type": "string", "description": "Optional message title (used by DingTalk, Bark, ntfy, or generic metadata)."},
            "url": {"type": "string", "description": "Optional target HTTP(S) URL (defaults to configured outboundUrl)."},
            "preset": {
                "type": "string",
                "enum": sorted(VALID_OUTBOUND_PRESETS),
                "description": "Optional outbound payload preset override.",
            },
            "jsonPayload": {
                "type": "object",
                "description": "Optional raw JSON object payload to POST directly instead of preset formatting.",
            },
            "priority": {
                "type": "string",
                "enum": ["low", "normal", "high", "urgent"],
                "description": "Optional priority hint (used by ntfy and generic metadata).",
            },
            "meta": {
                "type": "object",
                "description": "Optional extra metadata object for generic_json preset.",
            },
        },
    },
)
async def tool_webhook_send(inp: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_config()
    raw_json = inp.get("jsonPayload")
    if raw_json is not None and not isinstance(raw_json, dict):
        raise ValueError("'jsonPayload' must be a JSON object")
    text = str(inp.get("text") or "") if inp.get("text") is not None else ""
    if raw_json is None and not text.strip():
        raise ValueError("Either non-empty 'text' or 'jsonPayload' is required")

    url_override = str(inp.get("url") or "").strip() or None
    preset_override = str(inp.get("preset") or "").strip() or None
    title = str(inp.get("title") or "").strip()
    priority = str(inp.get("priority") or "").strip()
    meta = inp.get("meta") if isinstance(inp.get("meta"), dict) else {}

    status, used_preset, ext_id = await deliver_outbound(
        cfg=cfg,
        text=text,
        title=title,
        action="send",
        bot={"id": conn.connector_id or "webhook", "name": "Yi Console"},
        meta=meta,
        url_override=url_override,
        preset_override=preset_override,
        priority=priority,
        raw_json_payload=raw_json,
    )
    return {
        "ok": True,
        "status": status,
        "preset": used_preset,
        "externalId": ext_id,
    }


# ---------- --check-config CLI Mode ----------


def _probe_port_availability(host: str, port: int) -> Optional[str]:
    """Non-blocking port availability check that never fails on EADDRINUSE / WSAEADDRINUSE."""
    bind_host = host[1:-1] if (host.startswith("[") and host.endswith("]")) else host
    af = socket.AF_INET6 if _is_ipv6_bind_host(bind_host) else socket.AF_INET
    sock = socket.socket(af, socket.SOCK_STREAM)
    try:
        sock.bind((bind_host, port))
        return None
    except OSError as exc:
        if (
            exc.errno in (errno.EADDRINUSE, getattr(errno, "WSAEADDRINUSE", -1))
            or getattr(exc, "winerror", None) == 10048
        ):
            return f"port {port} is already in use (normal if this connector is currently running)"
        return f"port probe note on {host}:{port}: {exc.strerror or exc}"
    finally:
        with contextlib.suppress(Exception):
            sock.close()


def validate_config_report(raw_cfg: Optional[Dict[str, Any]] = None) -> Tuple[int, Dict[str, Any]]:
    """Validate configuration for `--check-config` and return (exit_code, result_dict)."""
    cfg_dict = raw_cfg if isinstance(raw_cfg, dict) else (conn.config if isinstance(conn.config, dict) else {})
    scrub_list = [
        str(cfg_dict.get("inboundSecret") or "").strip(),
        str(cfg_dict.get("outboundSecret") or "").strip(),
    ]
    try:
        cfg = load_config(cfg_dict, strict=True)
    except ConfigValidationError as exc:
        return 1, {"ok": False, "error": redact_secrets(str(exc), scrub_list)}

    if not cfg.listen_enabled and not cfg.outbound_url:
        return 1, {"ok": False, "error": "At least one of listenEnabled or outboundUrl must be configured"}

    notes: List[str] = []

    if cfg.listen_enabled:
        # Validate listenHost can be parsed or resolved locally.
        bind_host = cfg.listen_host[1:-1] if (cfg.listen_host.startswith("[") and cfg.listen_host.endswith("]")) else cfg.listen_host
        try:
            ipaddress.ip_address(bind_host)
        except ValueError:
            try:
                socket.getaddrinfo(bind_host, cfg.listen_port, type=socket.SOCK_STREAM)
            except OSError as exc:
                return 1, {"ok": False, "error": f"Invalid listenHost {cfg.listen_host!r}: {exc}"}
        note = _probe_port_availability(cfg.listen_host, cfg.listen_port)
        notes.append(f"inbound {cfg.listen_host}:{cfg.listen_port}{cfg.listen_path}")
        if note:
            notes.append(note)

    if cfg.outbound_url:
        try:
            parsed = validate_outbound_url(cfg.outbound_url, allow_private=cfg.allow_private_outbound)
            if not cfg.allow_private_outbound and parsed.hostname:
                # If DNS resolves locally (e.g. hosts file or internal DNS), catch SSRF targets right away.
                try:
                    ipaddress.ip_address(parsed.hostname.split("%", 1)[0])
                except ValueError:
                    try:
                        infos = socket.getaddrinfo(
                            parsed.hostname,
                            parsed.port or (443 if parsed.scheme.lower() == "https" else 80),
                            type=socket.SOCK_STREAM,
                        )
                    except OSError:
                        infos = []
                    for _af, _st, _pr, _cn, sockaddr in infos:
                        if is_ip_blocked(str(sockaddr[0])):
                            raise SsrfBlockedError("Outbound URL resolved to a blocked private/loopback IP address")
        except SsrfBlockedError as exc:
            return 1, {"ok": False, "error": redact_secrets(str(exc), scrub_list)}
        notes.append(f"outbound preset={cfg.outbound_preset}")

    return 0, {"ok": True, "detail": "Webhook configuration valid (" + "; ".join(notes) + ")"}


def _check_config() -> int:
    code, result = validate_config_report()
    print(json.dumps(result, ensure_ascii=False))
    return code


async def _run_connector() -> None:
    loop = asyncio.get_running_loop()
    installed_loop_sigs: List[Any] = []
    for sig_name in ("SIGTERM", "SIGINT"):
        sig = getattr(signal, sig_name, None)
        if sig is None:
            continue
        try:
            loop.add_signal_handler(sig, conn.stop)
            installed_loop_sigs.append(sig)
        except (NotImplementedError, RuntimeError, ValueError):
            def _fallback_handler(_signum: int, _frame: Any) -> None:
                if not loop.is_closed():
                    with contextlib.suppress(RuntimeError):
                        loop.call_soon_threadsafe(conn.stop)

            with contextlib.suppress(Exception):
                signal.signal(sig, _fallback_handler)

    try:
        await conn.run()
    finally:
        for sig in installed_loop_sigs:
            with contextlib.suppress(Exception):
                loop.remove_signal_handler(sig)
        await asyncio.to_thread(_stop_inbound_server)


def main() -> int:
    if "--check-config" in sys.argv:
        return _check_config()
    try:
        asyncio.run(_run_connector())
    except KeyboardInterrupt:
        pass
    finally:
        _stop_inbound_server()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
