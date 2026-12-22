#!/usr/bin/env python3
"""Official Universal Email (IMAP + SMTP) Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- Strictly isolated IMAP connections: one dedicated background IDLE/polling connection and
  short-lived per-request connections for MCP tools, `context/read`, and `media/fetch`.
- RFC 2177 IMAP IDLE push with 20-minute re-IDLE renewal and seamless interval-polling fallback.
- First-start UIDVALIDITY + highest-UID baseline so historical inbox mail is never flooded.
- Bounded persistent KV state (< 32 KiB) for UID cursor, sent Message-ID LRU, and thread cache.
- Robust RFC 2047 / MIME decoding (UTF-8, GB18030/GBK, Big5, Latin-1), plain-text preference
  with clean HTML stripping, thread correlation via References / In-Reply-To, and self-loop guard.
- SMTP outbound delivery with strict RFC 5322 header-injection defense and typed OutboxError
  dispositions (`permanent` vs `retryable`).
- Exposes standard MCP server `email` (`email_list_folders`, `email_search`, `email_read`, `email_send`).
"""

from __future__ import annotations

import asyncio
import base64
import codecs
import contextlib
import email
import email.header
import email.message
import email.utils
import imaplib
import json
import mimetypes
import os
import re
import select
import smtplib
import socket
import ssl
import sys
import threading
import time
from collections import OrderedDict
from dataclasses import dataclass, field
from datetime import datetime, timezone
from html.parser import HTMLParser
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError, YcpConnector  # noqa: E402

PROMPT_HINT = """Universal Email (IMAP / SMTP) connector.
- Inbound emails arrive as `eventType: "email.received"`, `channelType: "email"`, and `isThreadScoped: true` with `thread.id = "email:<root-message-id>"`.
- Replies automatically set `In-Reply-To`, `References`, and `Re:` subjects from thread metadata.
- Attachments expose `fetchRef = "<uid>:<part_idx>"` for `media/fetch`; thread history is available via `context/read`.
- Exposes a standard MCP server `email` (discover tools via `yi_mcp` `mcp_guide("email")`): `email_list_folders`, `email_search`, `email_read`, `email_send`.
"""

conn = YcpConnector(
    name="email",
    version="1.0.0",
    capabilities=[
        "inbox",
        "outbox",
        "mcp",
        "resources.context",
        "resources.media",
    ],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="email",
    mcp_description="Universal Email (IMAP / SMTP) MCP server (list folders, search emails, read email, send email)",
)

# 5.5 MiB raw (~7.33 MiB Base64), staying safely under the 8 MiB YCP WS message limit.
MAX_INLINE_MEDIA_BYTES = 11 * 512 * 1024
# Strictly bounded well below YCP's 64 KiB kv/set limit.
MAX_KV_STATE_BYTES = 28 * 1024
KV_STATE_KEY = "email_state_v1"
BOT_HEADER_NAME = "X-Yi-Console-Bot"
BOT_HEADER_VALUE = "1"
IMAP_IDLE_RENEW_SEC = 20 * 60  # RFC 2177 recommends re-issuing IDLE before 29 min.
DEFAULT_IO_TIMEOUT_SEC = 20.0
# Keep total `--check-config` time comfortably below daemon's 12s `connectors.test` timeout
# even when validating both IMAP and SMTP sequentially.
CHECK_CONFIG_TOTAL_TIMEOUT_SEC = 9.5
CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC = 8.5
CHECK_CONFIG_STEP_TIMEOUT_SEC = 4.5
CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC = 5.0
CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC = 0.8
CHECK_CONFIG_LOGOUT_TIMEOUT_SEC = 0.5
CHECK_CONFIG_TIMEOUT_SEC = CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC

MAX_SENT_IDS = 200
MAX_THREAD_ENTRIES = 120
MAX_REFS_PER_THREAD = 10
MAX_UIDS_PER_THREAD = 20
MAX_SUBJECT_CACHE_CHARS = 200

_FORBIDDEN_HEADER_CHARS = ("\r", "\n", "\x00")
_EMAIL_ADDR_RE = re.compile(
    r"\A[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]{1,64}@"
    r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?"
    r"(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)+\Z"
)
_LOCALHOST_EMAIL_RE = re.compile(r"\A[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]{1,64}@localhost\Z", re.IGNORECASE)
_HOST_RE = re.compile(r"\A[A-Za-z0-9._:-]{1,255}\Z")
_MSG_ID_TOKEN_RE = re.compile(r"<[^<>\s\x00-\x1f\x7f]{1,512}>")
_MSG_ID_INNER_RE = re.compile(r"\A[^<>\s\x00-\x1f\x7f]{1,512}\Z")
_UID_RE = re.compile(r"\A[1-9][0-9]*\Z")
_PART_IDX_RE = re.compile(r"\A[0-9]+\Z")
_IMAP_LIST_RE = re.compile(
    r'^\((?P<flags>[^)]*)\)\s+(?P<delim>"(?:\\.|[^"\\])*"|NIL)\s+(?P<name>.*)$'
)
_MONTH_NAMES = ("Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")
_MONTH_SET = frozenset(m.lower() for m in _MONTH_NAMES)
_IMAP_DATE_RE = re.compile(r"\A(\d{1,2})-([A-Za-z]{3})-(\d{4})\Z")
_ISO_DATE_RE = re.compile(r"\A(\d{4})-(\d{2})-(\d{2})\Z")


# ---------- Security, Validation & Encoding Helpers ----------


def redact_secret(text: str, secret: str) -> str:
    """Scrub secret credentials from error or log strings."""
    if not secret:
        return text
    return text.replace(secret, "***")


def _format_exc_redacted(exc: BaseException, secret: str) -> str:
    """Format an exception message with secret credentials scrubbed."""
    if exc.args and len(exc.args) == 1 and isinstance(exc.args[0], (bytes, bytearray)):
        raw = bytes(exc.args[0]).decode("utf-8", errors="replace")
    else:
        raw = str(exc)
    return redact_secret(raw, secret)


def validate_no_crlf_nul(value: Any, field_name: str) -> str:
    """Reject CR, LF, and NUL characters to prevent RFC 5322 / IMAP / SMTP injection."""
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a string")
    for ch in _FORBIDDEN_HEADER_CHARS:
        if ch in value:
            raise ValueError(f"{field_name} contains forbidden control characters (CR, LF, or NUL)")
    return value


def validate_header_value(value: Any, field_name: str, *, max_len: int = 998) -> str:
    """Validate an RFC 5322 header value against header injection."""
    cleaned = validate_no_crlf_nul(value, field_name).strip()
    if len(cleaned) > max_len:
        raise ValueError(f"{field_name} exceeds maximum length ({max_len})")
    return cleaned


def is_valid_email_address(addr: str) -> bool:
    if not isinstance(addr, str) or not addr:
        return False
    for ch in _FORBIDDEN_HEADER_CHARS:
        if ch in addr:
            return False
    if len(addr) > 320:
        return False
    return bool(_EMAIL_ADDR_RE.fullmatch(addr) or _LOCALHOST_EMAIL_RE.fullmatch(addr))


def validate_email_address(raw: Any, field_name: str = "email") -> str:
    """Strictly validate a single email address, rejecting CRLF/NUL and smuggling."""
    text = validate_no_crlf_nul(raw, field_name).strip()
    if not text:
        raise ValueError(f"{field_name} is required")
    if "," in text or ";" in text:
        raise ValueError(f"{field_name} must contain a single email address")
    if "<" in text or ">" in text:
        # Allow a single clean `Display Name <user@domain>` only if no extra angle brackets or control chars.
        if text.count("<") != 1 or text.count(">") != 1 or not text.endswith(">"):
            raise ValueError(f"Invalid email address in {field_name}: {text!r}")
        _name, parsed = email.utils.parseaddr(text)
        addr = parsed.strip()
    else:
        addr = text
    if not is_valid_email_address(addr):
        raise ValueError(f"Invalid email address in {field_name}: {text!r}")
    return addr


def parse_recipient_list(raw: Any, field_name: str, *, required: bool = True) -> List[str]:
    """Parse and strictly validate one or more email recipients (string or list of strings)."""
    if raw is None:
        if required:
            raise ValueError(f"{field_name} is required")
        return []
    items: List[str] = []
    if isinstance(raw, str):
        validate_no_crlf_nul(raw, field_name)
        stripped = raw.strip()
        if not stripped:
            if required:
                raise ValueError(f"{field_name} is required")
            return []
        if ";" in stripped:
            raise ValueError(f"{field_name} must separate addresses with commas, not semicolons")
        items = [part.strip() for part in stripped.split(",")]
    elif isinstance(raw, (list, tuple)):
        for elem in raw:
            validate_no_crlf_nul(elem, field_name)
            items.append(elem.strip())
    else:
        raise ValueError(f"{field_name} must be a string or list of email addresses")

    validated: List[str] = []
    seen = set()
    for item in items:
        if not item:
            raise ValueError(f"{field_name} contains an empty address entry")
        addr = validate_email_address(item, field_name)
        key = addr.lower()
        if key not in seen:
            seen.add(key)
            validated.append(addr)

    if required and not validated:
        raise ValueError(f"{field_name} must include at least one valid email address")
    return validated


def validate_message_id(raw: Any, field_name: str = "Message-ID") -> str:
    """Validate and canonicalize an RFC 5322 Message-ID as `<...>`."""
    text = validate_no_crlf_nul(raw, field_name).strip()
    if not text:
        raise ValueError(f"{field_name} cannot be empty")
    if text.startswith("<") and text.endswith(">"):
        inner = text[1:-1]
    elif "<" in text or ">" in text:
        raise ValueError(f"Malformed {field_name}: {text!r}")
    else:
        inner = text
    if not inner or not _MSG_ID_INNER_RE.fullmatch(inner):
        raise ValueError(f"Invalid {field_name}: {text!r}")
    return f"<{inner}>"


def validate_references(raw: Any, field_name: str = "References") -> List[str]:
    """Validate a References header (string or list of Message-IDs) against header injection."""
    if raw is None:
        return []
    tokens: List[str] = []
    if isinstance(raw, str):
        validate_no_crlf_nul(raw, field_name)
        stripped = raw.strip()
        if not stripped:
            return []
        found = _MSG_ID_TOKEN_RE.findall(stripped)
        if found:
            # Ensure no unexpected non-whitespace junk outside angle brackets.
            leftover = _MSG_ID_TOKEN_RE.sub("", stripped).strip()
            if leftover:
                raise ValueError(f"Malformed {field_name} header")
            tokens = found
        else:
            tokens = stripped.split()
    elif isinstance(raw, (list, tuple)):
        for item in raw:
            validate_no_crlf_nul(item, field_name)
            s = item.strip()
            if s:
                tokens.append(s)
    else:
        raise ValueError(f"{field_name} must be a string or list of Message-IDs")

    out: List[str] = []
    seen = set()
    for tok in tokens:
        canon = validate_message_id(tok, field_name)
        if canon not in seen:
            seen.add(canon)
            out.append(canon)
    return out


def validate_hostname(raw: Any, field_name: str) -> str:
    text = validate_no_crlf_nul(raw, field_name).strip()
    if text.startswith("[") and text.endswith("]"):
        text = text[1:-1]
    if not text or not _HOST_RE.fullmatch(text) or text.startswith("-"):
        raise ValueError(f"Invalid {field_name}: {raw!r}")
    return text


def validate_port(raw: Any, field_name: str, default: int) -> int:
    if raw is None or raw == "":
        return default
    if isinstance(raw, bool):
        raise ValueError(f"{field_name} must be an integer between 1 and 65535")
    try:
        port = int(raw)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{field_name} must be an integer between 1 and 65535") from exc
    if port < 1 or port > 65535:
        raise ValueError(f"{field_name} must be between 1 and 65535, got {port}")
    return port


def validate_security(raw: Any, field_name: str, default: str = "ssl") -> str:
    if raw is None or raw == "":
        return default
    val = str(raw).strip().lower()
    if val not in ("ssl", "starttls", "none"):
        raise ValueError(f"{field_name} must be one of 'ssl', 'starttls', or 'none', got {raw!r}")
    return val


def validate_folder(raw: Any, default: str = "INBOX") -> str:
    if raw is None or (isinstance(raw, str) and not raw.strip()):
        return default
    val = validate_no_crlf_nul(raw, "folder").strip()
    if len(val) > 256:
        raise ValueError("folder name exceeds 256 characters")
    return val


def sanitize_filename(name: Optional[str], fallback: str) -> str:
    if not name:
        return fallback
    cleaned = name.replace("\r", "").replace("\n", "").replace("\x00", "").strip()
    cleaned = cleaned.replace("/", "_").replace("\\", "_")
    return cleaned or fallback


def quote_imap_mailbox(folder: str) -> str:
    """Encode and quote an IMAP mailbox name safely for SELECT / STATUS commands."""
    validate_folder(folder)
    encoded = encode_imap_utf7(folder) if not folder.isascii() else folder
    escaped = encoded.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def encode_imap_utf7(text: str) -> str:
    """Encode a Unicode mailbox name to RFC 3501 Modified UTF-7."""
    out: List[str] = []
    buf: List[str] = []

    def _flush() -> None:
        if not buf:
            return
        raw = "".join(buf).encode("utf-16-be")
        b64 = base64.b64encode(raw).decode("ascii").rstrip("=").replace("/", ",")
        out.append("&" + b64 + "-")
        buf.clear()

    for ch in text:
        o = ord(ch)
        if 0x20 <= o <= 0x7E:
            _flush()
            out.append("&-" if ch == "&" else ch)
        else:
            buf.append(ch)
    _flush()
    return "".join(out)


def decode_imap_utf7(raw: str) -> str:
    """Decode an RFC 3501 Modified UTF-7 mailbox name into Unicode."""
    out: List[str] = []
    i = 0
    n = len(raw)
    while i < n:
        if raw[i] != "&":
            out.append(raw[i])
            i += 1
            continue
        end = raw.find("-", i + 1)
        if end == -1:
            out.append(raw[i:])
            break
        if end == i + 1:
            out.append("&")
        else:
            segment = raw[i + 1 : end].replace(",", "/")
            pad = (-len(segment)) % 4
            try:
                decoded = base64.b64decode(segment + ("=" * pad)).decode("utf-16-be", errors="replace")
                out.append(decoded)
            except Exception:
                out.append(raw[i : end + 1])
        i = end + 1
    return "".join(out)


def sanitize_imap_search_string(value: str, field_name: str) -> str:
    """Escape and quote an ASCII search string to prevent IMAP SEARCH command injection."""
    validate_no_crlf_nul(value, field_name)
    if len(value) > 512:
        raise ValueError(f"{field_name} exceeds maximum search length (512)")
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def format_imap_since_date(raw: str) -> str:
    """Validate and format a `since` date string (`YYYY-MM-DD` or `DD-Mon-YYYY`) for IMAP SINCE."""
    s = validate_no_crlf_nul(raw, "since").strip()
    m_iso = _ISO_DATE_RE.fullmatch(s)
    if m_iso:
        dt = datetime(int(m_iso.group(1)), int(m_iso.group(2)), int(m_iso.group(3)))
        return f"{dt.day:02d}-{_MONTH_NAMES[dt.month - 1]}-{dt.year:04d}"
    m_imap = _IMAP_DATE_RE.fullmatch(s)
    if m_imap and m_imap.group(2).lower() in _MONTH_SET:
        day = int(m_imap.group(1))
        month_idx = [m.lower() for m in _MONTH_NAMES].index(m_imap.group(2).lower()) + 1
        year = int(m_imap.group(3))
        dt = datetime(year, month_idx, day)
        return f"{dt.day:02d}-{_MONTH_NAMES[dt.month - 1]}-{dt.year:04d}"
    raise ValueError(f"Invalid 'since' date {raw!r}; expected YYYY-MM-DD or DD-Mon-YYYY")


def build_ssl_context(ca_bundle_path: str = "") -> ssl.SSLContext:
    """Create a verified TLS context with optional custom CA bundle and macOS fallback."""
    if ca_bundle_path:
        expanded = os.path.expanduser(ca_bundle_path.strip())
        if not os.path.isfile(expanded):
            raise ValueError(f"CA bundle file not found: {expanded}")
        return ssl.create_default_context(cafile=expanded)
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


# ---------- Configuration ----------


@dataclass
class EmailConfig:
    email_address: str
    username: str
    password: str
    imap_host: str
    imap_port: int = 993
    imap_security: str = "ssl"
    smtp_host: str = ""
    smtp_port: int = 465
    smtp_security: str = "ssl"
    folder: str = "INBOX"
    poll_interval_sec: int = 30
    use_idle: bool = True
    mark_seen: bool = False
    default_recipient: str = ""
    ca_bundle_path: str = ""
    max_body_chars: int = 16000

    @classmethod
    def from_dict(cls, raw_cfg: Optional[Dict[str, Any]] = None) -> "EmailConfig":
        cfg = raw_cfg if isinstance(raw_cfg, dict) else {}

        def _get(key: str, env_key: str, default: Any = None) -> Any:
            val = cfg.get(key)
            if val is not None and (not isinstance(val, str) or val.strip() != ""):
                return val
            env_val = os.environ.get(env_key)
            if env_val is not None and env_val.strip() != "":
                return env_val.strip()
            return default

        raw_email = _get("emailAddress", "EMAIL_ADDRESS", "")
        raw_imap_host = _get("imapHost", "EMAIL_IMAP_HOST", "")
        raw_password = _get("password", "EMAIL_PASSWORD", "")

        missing: List[str] = []
        if not isinstance(raw_email, str) or not raw_email.strip():
            missing.append("emailAddress")
        if not isinstance(raw_imap_host, str) or not raw_imap_host.strip():
            missing.append("imapHost")
        if not isinstance(raw_password, str) or not raw_password:
            missing.append("password")
        if missing:
            raise ValueError(f"Missing required field(s): {', '.join(missing)}")

        email_address = validate_email_address(raw_email, "emailAddress")
        imap_host = validate_hostname(raw_imap_host, "imapHost")
        password = validate_no_crlf_nul(raw_password, "password")

        raw_username = _get("username", "EMAIL_USERNAME", "")
        username = validate_no_crlf_nul(raw_username, "username").strip() if raw_username else email_address

        imap_security = validate_security(_get("imapSecurity", "EMAIL_IMAP_SECURITY", "ssl"), "imapSecurity", "ssl")
        default_imap_port = 993 if imap_security == "ssl" else 143
        imap_port = validate_port(_get("imapPort", "EMAIL_IMAP_PORT", None), "imapPort", default_imap_port)

        raw_smtp_host = _get("smtpHost", "EMAIL_SMTP_HOST", "")
        smtp_host = validate_hostname(raw_smtp_host, "smtpHost") if raw_smtp_host else ""
        smtp_security = validate_security(_get("smtpSecurity", "EMAIL_SMTP_SECURITY", "ssl"), "smtpSecurity", "ssl")
        default_smtp_port = 465 if smtp_security == "ssl" else (587 if smtp_security == "starttls" else 25)
        smtp_port = validate_port(_get("smtpPort", "EMAIL_SMTP_PORT", None), "smtpPort", default_smtp_port)

        folder = validate_folder(_get("folder", "EMAIL_FOLDER", "INBOX"), "INBOX")

        raw_poll = _get("pollIntervalSec", "EMAIL_POLL_INTERVAL_SEC", 30)
        try:
            poll_sec = int(raw_poll) if not isinstance(raw_poll, bool) else 30
        except (TypeError, ValueError):
            poll_sec = 30
        poll_sec = max(10, min(3600, poll_sec))

        raw_idle = _get("useIdle", "EMAIL_USE_IDLE", True)
        use_idle = raw_idle if isinstance(raw_idle, bool) else str(raw_idle).strip().lower() not in ("0", "false", "no")

        raw_seen = _get("markSeen", "EMAIL_MARK_SEEN", False)
        mark_seen = raw_seen if isinstance(raw_seen, bool) else str(raw_seen).strip().lower() in ("1", "true", "yes")

        raw_default_rcpt = _get("defaultRecipient", "EMAIL_DEFAULT_RECIPIENT", "")
        default_recipient = (
            validate_email_address(raw_default_rcpt, "defaultRecipient") if raw_default_rcpt else ""
        )

        raw_ca = _get("caBundlePath", "EMAIL_CA_BUNDLE_PATH", "")
        ca_bundle_path = validate_no_crlf_nul(raw_ca, "caBundlePath").strip() if raw_ca else ""
        if ca_bundle_path:
            expanded = os.path.expanduser(ca_bundle_path)
            if not os.path.isfile(expanded):
                raise ValueError(f"caBundlePath file does not exist: {expanded}")

        raw_max_body = _get("maxBodyChars", "EMAIL_MAX_BODY_CHARS", 16000)
        try:
            max_body_chars = int(raw_max_body) if not isinstance(raw_max_body, bool) else 16000
        except (TypeError, ValueError):
            max_body_chars = 16000
        max_body_chars = max(500, min(100000, max_body_chars))

        return cls(
            email_address=email_address,
            username=username,
            password=password,
            imap_host=imap_host,
            imap_port=imap_port,
            imap_security=imap_security,
            smtp_host=smtp_host,
            smtp_port=smtp_port,
            smtp_security=smtp_security,
            folder=folder,
            poll_interval_sec=poll_sec,
            use_idle=use_idle,
            mark_seen=mark_seen,
            default_recipient=default_recipient,
            ca_bundle_path=ca_bundle_path,
            max_body_chars=max_body_chars,
        )


def load_active_config() -> EmailConfig:
    return EmailConfig.from_dict(conn.config)


# ---------- MIME & Encoding Parser ----------


_CHARSET_ALIASES = {
    "gb2312": "gb18030",
    "gb_2312-80": "gb18030",
    "gbk": "gb18030",
    "cp936": "gb18030",
    "ms936": "gb18030",
    "big5": "big5hkscs",
    "x-gbk": "gb18030",
}
_EXPLICIT_FALLBACK_CHARSETS = ("utf-8", "gb18030", "gbk", "big5")
_UNDECLARED_FALLBACK_CHARSETS = ("utf-8", "gb18030", "gbk", "big5", "latin-1")


def decode_bytes_safe(data: bytes, charset: Optional[str]) -> str:
    """Decode bytes honoring declared charset (including GB18030/GBK/Big5/UTF-8) with safe fallback."""
    if not data:
        return ""
    candidates: List[str] = []
    declared_primary: Optional[str] = None
    if charset:
        norm = charset.strip().lower().strip("\"'")
        if norm and norm not in ("unknown-8bit", "x-unknown", "default"):
            mapped = _CHARSET_ALIASES.get(norm, norm)
            try:
                codecs.lookup(mapped)
                candidates.append(mapped)
                declared_primary = mapped
            except LookupError:
                pass
            if norm != mapped:
                try:
                    codecs.lookup(norm)
                    candidates.append(norm)
                    if declared_primary is None:
                        declared_primary = norm
                except LookupError:
                    pass

    fallbacks = _EXPLICIT_FALLBACK_CHARSETS if declared_primary is not None else _UNDECLARED_FALLBACK_CHARSETS
    for fb in fallbacks:
        if fb not in candidates:
            candidates.append(fb)
    for cs in candidates:
        try:
            return data.decode(cs)
        except (UnicodeDecodeError, LookupError):
            continue
    primary = declared_primary or "utf-8"
    return data.decode(primary, errors="replace")


def decode_mime_header(raw: Any) -> str:
    """Decode RFC 2047 MIME headers cleanly across UTF-8, GB18030/GBK, Big5, and Latin-1."""
    if raw is None:
        return ""
    text = str(raw)
    if not text:
        return ""
    try:
        chunks = email.header.decode_header(text)
    except Exception:
        return text.replace("\r", " ").replace("\n", " ").strip()
    parts: List[str] = []
    for chunk, cs in chunks:
        if isinstance(chunk, bytes):
            parts.append(decode_bytes_safe(chunk, cs))
        else:
            parts.append(str(chunk))
    joined = "".join(parts)
    return re.sub(r"[\r\n]+", " ", joined).strip()


def parse_header_addresses(raw_headers: Sequence[Any]) -> List[Tuple[str, str]]:
    """Parse RFC 5322 address list headers, decoding display names safely."""
    raw_strs = [str(h) for h in raw_headers if h is not None and str(h).strip()]
    if not raw_strs:
        return []
    out: List[Tuple[str, str]] = []
    seen = set()
    for raw_name, raw_addr in email.utils.getaddresses(raw_strs):
        addr = raw_addr.strip()
        if not addr or not is_valid_email_address(addr):
            continue
        name = decode_mime_header(raw_name).strip()
        key = addr.lower()
        if key not in seen:
            seen.add(key)
            out.append((name, addr))
    return out


class _HtmlToTextParser(HTMLParser):
    """Pure-stdlib HTML-to-plain-text converter skipping <script>/<style>/<head>/<noscript>."""

    _SKIP_TAGS = frozenset({"script", "style", "head", "noscript", "title", "template"})
    _HEAD_IMPLICIT_CLOSE_TAGS = frozenset({"head", "title"})
    _BLOCK_TAGS = frozenset(
        {"p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "hr", "pre", "section", "article"}
    )

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self._skip_stack: List[str] = []
        self._parts: List[str] = []

    def handle_starttag(self, tag: str, attrs: List[Tuple[str, Optional[str]]]) -> None:
        t = tag.lower()
        if t == "body":
            # HTML5 allows omitting </head> (and malformed HTML may omit </title>); close them on <body>.
            while self._skip_stack and self._skip_stack[-1] in self._HEAD_IMPLICIT_CLOSE_TAGS:
                self._skip_stack.pop()
            if "head" in self._skip_stack:
                idx = len(self._skip_stack) - 1 - self._skip_stack[::-1].index("head")
                if all(tag_name in self._HEAD_IMPLICIT_CLOSE_TAGS for tag_name in self._skip_stack[idx:]):
                    del self._skip_stack[idx:]
            return
        if t in self._SKIP_TAGS:
            self._skip_stack.append(t)
            return
        if self._skip_stack:
            return
        if t == "br":
            self._parts.append("\n")
        elif t == "li":
            self._parts.append("\n- ")
        elif t in self._BLOCK_TAGS:
            self._parts.append("\n")

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t in self._SKIP_TAGS:
            if t in self._skip_stack:
                idx = len(self._skip_stack) - 1 - self._skip_stack[::-1].index(t)
                del self._skip_stack[idx:]
            return
        if self._skip_stack:
            return
        if t in self._BLOCK_TAGS:
            self._parts.append("\n")

    def handle_data(self, data: str) -> None:
        if self._skip_stack or not data:
            return
        self._parts.append(data)

    def get_text(self) -> str:
        raw = "".join(self._parts)
        raw = raw.replace("\r\n", "\n").replace("\r", "\n")
        lines = [re.sub(r"[ \t]+", " ", line).strip() for line in raw.split("\n")]
        cleaned = "\n".join(lines)
        cleaned = re.sub(r"\n{3,}", "\n\n", cleaned)
        return cleaned.strip()


def html_to_text(html_body: str) -> str:
    parser = _HtmlToTextParser()
    parser.feed(html_body)
    parser.close()
    return parser.get_text()


def _extract_msg_ids(raw_values: Sequence[Any]) -> List[str]:
    ids: List[str] = []
    seen = set()
    for val in raw_values:
        if not val:
            continue
        text = str(val).replace("\r", " ").replace("\n", " ").strip()
        matches = _MSG_ID_TOKEN_RE.findall(text)
        if matches:
            for m in matches:
                if m not in seen:
                    seen.add(m)
                    ids.append(m)
        else:
            for tok in text.split():
                tok_clean = tok.strip("<>")
                if tok_clean and "@" in tok_clean and _MSG_ID_INNER_RE.fullmatch(tok_clean):
                    canon = f"<{tok_clean}>"
                    if canon not in seen:
                        seen.add(canon)
                        ids.append(canon)
    return ids


def _strip_angle_brackets(mid: str) -> str:
    s = mid.strip()
    if s.startswith("<") and s.endswith(">"):
        return s[1:-1]
    return s


def _mime_to_attachment_kind(mime_type: str) -> str:
    lower = (mime_type or "").lower()
    if lower.startswith("image/"):
        return "image"
    if lower.startswith("audio/"):
        return "audio"
    if lower.startswith("video/"):
        return "video"
    return "file"


def _parse_date_ms(raw_date: str) -> int:
    if raw_date:
        try:
            dt = email.utils.parsedate_to_datetime(raw_date)
            if dt is not None:
                if dt.tzinfo is None:
                    dt = dt.replace(tzinfo=timezone.utc)
                return int(dt.timestamp() * 1000)
        except Exception:
            pass
    return int(time.time() * 1000)


def _extract_priority(msg: email.message.Message) -> str:
    importance = str(msg.get("Importance") or "").strip().lower()
    if importance == "high":
        return "high"
    if importance == "low":
        return "low"
    x_prio = str(msg.get("X-Priority") or "").strip()
    if x_prio.startswith(("1", "2")):
        return "high"
    if x_prio.startswith(("4", "5")):
        return "low"
    return "normal"


@dataclass
class ParsedEmail:
    uid: int
    uidvalidity: str
    folder: str
    message_id: str
    in_reply_to: Optional[str]
    references: List[str]
    root_id: str
    thread_id: str
    event_id: str
    subject: str
    from_addr: str
    from_name: str
    reply_to_addr: str
    to_addrs: List[str]
    cc_addrs: List[str]
    raw_date: str
    occurred_at_ms: int
    body: str
    formatted_text: str
    attachments: List[Dict[str, Any]]
    priority: str
    is_bot_message: bool


def parse_email_message(
    raw_bytes: bytes,
    *,
    uid: int,
    uidvalidity: str = "",
    folder: str = "INBOX",
    default_folder: Optional[str] = None,
    max_body_chars: int = 16000,
) -> ParsedEmail:
    """Parse raw RFC 822 email bytes into structured fields, body, thread IDs, and attachment metadata."""
    msg = email.message_from_bytes(raw_bytes)

    msg_ids = _extract_msg_ids(msg.get_all("Message-ID") or [])
    message_id = msg_ids[0] if msg_ids else ""
    in_reply_ids = _extract_msg_ids(msg.get_all("In-Reply-To") or [])
    in_reply_to = in_reply_ids[0] if in_reply_ids else None
    references = _extract_msg_ids(msg.get_all("References") or [])

    if references:
        root_canon = references[0]
    elif in_reply_to:
        root_canon = in_reply_to
    elif message_id:
        root_canon = message_id
    else:
        root_canon = f"<uid-{uidvalidity or '0'}-{uid}>"

    root_id = _strip_angle_brackets(root_canon)
    thread_id = f"email:{root_id}"

    if message_id and len(message_id) <= 256 and not any(c in message_id for c in _FORBIDDEN_HEADER_CHARS):
        event_id = message_id
    else:
        event_id = f"email:{uidvalidity or '0'}:{uid}"

    subject = decode_mime_header(msg.get("Subject"))
    from_list = parse_header_addresses(msg.get_all("From") or [])
    from_name, from_addr = from_list[0] if from_list else ("", "")
    reply_to_list = parse_header_addresses(msg.get_all("Reply-To") or [])
    reply_to_addr = reply_to_list[0][1] if reply_to_list else from_addr
    to_addrs = [addr for _, addr in parse_header_addresses(msg.get_all("To") or [])]
    cc_addrs = [addr for _, addr in parse_header_addresses(msg.get_all("Cc") or [])]

    raw_date = str(msg.get("Date") or "").strip()
    occurred_at_ms = _parse_date_ms(raw_date)
    priority = _extract_priority(msg)
    bot_hdr = str(msg.get(BOT_HEADER_NAME) or "").strip()
    is_bot_message = bot_hdr not in ("", "0", "false", "False")

    plain_parts: List[str] = []
    html_parts: List[str] = []
    attachments: List[Dict[str, Any]] = []

    for part_idx, part in enumerate(msg.walk()):
        if part.is_multipart():
            continue
        content_type = (part.get_content_type() or "application/octet-stream").lower()
        disposition = (part.get_content_disposition() or "").lower()
        raw_filename = part.get_filename()
        decoded_filename = decode_mime_header(raw_filename) if raw_filename else ""
        payload = part.get_payload(decode=True)
        if payload is None:
            raw_str = part.get_payload()
            payload = raw_str.encode("utf-8", errors="replace") if isinstance(raw_str, str) else b""

        is_attachment = (
            disposition == "attachment"
            or bool(decoded_filename)
            or content_type not in ("text/plain", "text/html")
        )
        if is_attachment:
            ext = mimetypes.guess_extension(content_type) or ""
            fname = sanitize_filename(decoded_filename, f"attachment-{part_idx}{ext}")
            part_id = f"{uid}:{part_idx}"
            fetch_ref = (
                f"{folder}|{part_id}"
                if (default_folder is not None and folder != default_folder)
                else part_id
            )
            size = len(payload)
            attachments.append(
                {
                    "id": part_id,
                    "kind": _mime_to_attachment_kind(content_type),
                    "name": fname,
                    "mimeType": content_type,
                    "size": size,
                    "sizeBytes": size,
                    "fetchRef": fetch_ref,
                }
            )
            continue

        decoded_text = decode_bytes_safe(payload, part.get_content_charset())
        if content_type == "text/plain":
            if decoded_text.strip():
                plain_parts.append(decoded_text.replace("\r\n", "\n").replace("\r", "\n").strip())
        elif content_type == "text/html":
            if decoded_text.strip():
                html_parts.append(decoded_text)

    if plain_parts:
        body = "\n\n".join(plain_parts).strip()
    elif html_parts:
        body = "\n\n".join(html_to_text(h) for h in html_parts if h.strip()).strip()
    else:
        body = ""

    if len(body) > max_body_chars:
        body = body[:max_body_chars].rstrip() + "\n...[truncated]"

    if subject and body:
        formatted_text = f"Subject: {subject}\n\n{body}"
    elif subject:
        formatted_text = f"Subject: {subject}"
    else:
        formatted_text = body

    return ParsedEmail(
        uid=uid,
        uidvalidity=uidvalidity,
        folder=folder,
        message_id=message_id,
        in_reply_to=in_reply_to,
        references=references,
        root_id=root_id,
        thread_id=thread_id,
        event_id=event_id,
        subject=subject,
        from_addr=from_addr,
        from_name=from_name,
        reply_to_addr=reply_to_addr,
        to_addrs=to_addrs,
        cc_addrs=cc_addrs,
        raw_date=raw_date,
        occurred_at_ms=occurred_at_ms,
        body=body,
        formatted_text=formatted_text,
        attachments=attachments,
        priority=priority,
        is_bot_message=is_bot_message,
    )


# ---------- Bounded Persistent State (Strictly < 32 KiB) ----------


class EmailStateStore:
    """In-memory + YCP KV state holding UID cursor, sent Message-ID LRU, and thread cache."""

    def __init__(self, *, max_bytes: int = MAX_KV_STATE_BYTES) -> None:
        self.max_bytes = max_bytes
        self.folder: str = ""
        self.uidvalidity: Optional[str] = None
        self.last_uid: int = 0
        self._sent_ids: "OrderedDict[str, None]" = OrderedDict()
        self._threads: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self._loaded: bool = False
        self._lock = asyncio.Lock()

    def reset_for_tests(self) -> None:
        self.folder = ""
        self.uidvalidity = None
        self.last_uid = 0
        self._sent_ids.clear()
        self._threads.clear()
        self._loaded = False

    def load_from_json(self, raw: Optional[str]) -> None:
        self.folder = ""
        self.uidvalidity = None
        self.last_uid = 0
        self._sent_ids.clear()
        self._threads.clear()
        if not raw:
            self._loaded = True
            return
        try:
            data = json.loads(raw)
        except Exception:
            self._loaded = True
            return
        if not isinstance(data, dict):
            self._loaded = True
            return
        if isinstance(data.get("folder"), str):
            self.folder = data["folder"]
        uv = data.get("uidvalidity")
        self.uidvalidity = str(uv) if uv is not None and str(uv) else None
        try:
            self.last_uid = max(0, int(data.get("last_uid") or 0))
        except (TypeError, ValueError):
            self.last_uid = 0

        raw_sent = data.get("sent_ids")
        if isinstance(raw_sent, list):
            for item in raw_sent[-MAX_SENT_IDS:]:
                if isinstance(item, str) and item.strip():
                    self._sent_ids[item.strip().lower()] = None

        raw_threads = data.get("threads")
        if isinstance(raw_threads, dict):
            for tid, meta in raw_threads.items():
                if isinstance(tid, str) and isinstance(meta, dict):
                    self._threads[tid] = dict(meta)
            while len(self._threads) > MAX_THREAD_ENTRIES:
                self._threads.popitem(last=False)
        self._loaded = True

    def serialize(self) -> str:
        """Serialize state to compact JSON strictly bounded under `self.max_bytes` (< 32 KiB)."""
        while len(self._sent_ids) > MAX_SENT_IDS:
            self._sent_ids.popitem(last=False)
        while len(self._threads) > MAX_THREAD_ENTRIES:
            self._threads.popitem(last=False)

        def _dump() -> str:
            payload = {
                "v": 1,
                "folder": self.folder,
                "uidvalidity": self.uidvalidity,
                "last_uid": self.last_uid,
                "sent_ids": list(self._sent_ids.keys()),
                "threads": dict(self._threads),
            }
            return json.dumps(payload, ensure_ascii=False, separators=(",", ":"))

        encoded = _dump()
        while len(encoded.encode("utf-8")) > self.max_bytes:
            if self._threads:
                self._threads.popitem(last=False)
            elif self._sent_ids:
                self._sent_ids.popitem(last=False)
            else:
                break
            encoded = _dump()
        return encoded

    def has_sent_message_id(self, message_id: str) -> bool:
        if not message_id:
            return False
        norm = message_id.strip().lower()
        if not norm.startswith("<"):
            norm = f"<{norm}>"
        return norm in self._sent_ids

    def record_sent_message_id(self, message_id: str) -> None:
        if not message_id:
            return
        norm = message_id.strip().lower()
        if not norm.startswith("<"):
            norm = f"<{norm}>"
        if len(norm) > 256:
            return
        if norm in self._sent_ids:
            self._sent_ids.move_to_end(norm)
        else:
            self._sent_ids[norm] = None
        while len(self._sent_ids) > MAX_SENT_IDS:
            self._sent_ids.popitem(last=False)

    def remove_sent_message_id(self, message_id: str) -> None:
        if not message_id:
            return
        norm = message_id.strip().lower()
        if not norm.startswith("<"):
            norm = f"<{norm}>"
        self._sent_ids.pop(norm, None)

    def record_thread(
        self,
        *,
        thread_id: str,
        root_id: str,
        message_id: str = "",
        references: Sequence[str] = (),
        subject: str = "",
        reply_to: str = "",
        sender: str = "",
        uid: Optional[int] = None,
        folder: str = "",
    ) -> None:
        existing = self._threads.get(thread_id)
        entry: Dict[str, Any] = dict(existing) if existing else {}

        root_canon = f"<{_strip_angle_brackets(root_id)}>" if root_id else entry.get("rootId", "")
        if root_canon:
            entry["rootId"] = root_canon[:256]
        if message_id:
            entry["lastMessageId"] = message_id[:256]

        # Build bounded References chain preserving root + most recent IDs.
        merged_refs: List[str] = []
        seen_refs = set()
        for r in list(entry.get("references") or []) + list(references) + ([message_id] if message_id else []):
            if not isinstance(r, str) or not r.strip():
                continue
            rc = r.strip()
            if not rc.startswith("<"):
                rc = f"<{rc}>"
            if rc not in seen_refs and len(rc) <= 256:
                seen_refs.add(rc)
                merged_refs.append(rc)
        if len(merged_refs) > MAX_REFS_PER_THREAD:
            merged_refs = [merged_refs[0]] + merged_refs[-(MAX_REFS_PER_THREAD - 1) :]
        if merged_refs:
            entry["references"] = merged_refs

        if subject:
            entry["subject"] = subject[:MAX_SUBJECT_CACHE_CHARS]
        if reply_to:
            entry["replyTo"] = reply_to[:256]
        if sender:
            entry["from"] = sender[:256]
        if folder:
            entry["folder"] = folder[:128]

        uids = [int(u) for u in (entry.get("uids") or []) if isinstance(u, int) and u > 0]
        if uid is not None and uid > 0 and uid not in uids:
            uids.append(uid)
            uids = sorted(uids)[-MAX_UIDS_PER_THREAD:]
        if uids:
            entry["uids"] = uids

        entry["updatedAt"] = int(time.time())
        if thread_id in self._threads:
            self._threads.move_to_end(thread_id)
        self._threads[thread_id] = entry
        while len(self._threads) > MAX_THREAD_ENTRIES:
            self._threads.popitem(last=False)

    def clear_cached_uids(self) -> None:
        """Drop cached folder-specific UID lists after UIDVALIDITY or folder changes."""
        for entry in self._threads.values():
            entry.pop("uids", None)

    def get_thread(self, thread_id: str) -> Optional[Dict[str, Any]]:
        if not thread_id:
            return None
        entry = self._threads.get(thread_id)
        return dict(entry) if entry is not None else None

    async def ensure_loaded(self, connector: YcpConnector) -> None:
        async with self._lock:
            if self._loaded:
                return
            # Let transient kv/get RPC failures propagate rather than marking loaded and clobbering persisted KV state.
            raw = await connector.kv_get(KV_STATE_KEY)
            self.load_from_json(raw)

    async def save(self, connector: YcpConnector) -> None:
        async with self._lock:
            payload = self.serialize()
            try:
                await connector.kv_set(KV_STATE_KEY, payload)
            except Exception as exc:
                sys.stderr.write(f"[email] warning: kv/set failed: {exc}\n")
                sys.stderr.flush()


state_store = EmailStateStore()


# ---------- Strictly Isolated IMAP Transport & RFC 2177 IDLE ----------


class _IdleNotSupportedError(RuntimeError):
    """Raised when the IMAP server does not support or rejects the IDLE command."""


class _UnbufferedImapReadMixin:
    """Guarantee exact-size literal reads on unbuffered RawIOBase (SocketIO) streams."""

    def read(self, size: int) -> bytes:
        if size <= 0:
            return b""
        buf = bytearray()
        while len(buf) < size:
            remaining = size - len(buf)
            chunk = self.file.read(min(remaining, 1024 * 1024))  # type: ignore[attr-defined]
            if not chunk:
                raise self.abort(  # type: ignore[attr-defined]
                    f"unexpected EOF while reading literal ({len(buf)}/{size} bytes)"
                )
            buf.extend(chunk)
        return bytes(buf)


class _UnbufferedIMAP4(_UnbufferedImapReadMixin, imaplib.IMAP4):
    """IMAP4 client with unbuffered socket file so select() + readline() never desync during IDLE."""

    def open(self, host: str = "", port: int = imaplib.IMAP4_PORT, timeout: Optional[float] = None) -> None:
        self.host = host
        self.port = port
        self.sock = self._create_socket(timeout)
        self.file = self.sock.makefile("rb", buffering=0)

    def starttls(self, ssl_context: Optional[ssl.SSLContext] = None) -> Tuple[str, List[Any]]:
        res = super().starttls(ssl_context=ssl_context)
        old_file = self.file
        self.file = self.sock.makefile("rb", buffering=0)
        with contextlib.suppress(Exception):
            old_file.close()
        return res


class _UnbufferedIMAP4_SSL(_UnbufferedImapReadMixin, imaplib.IMAP4_SSL):
    """IMAP4_SSL client with unbuffered socket file so select() + SSL.pending() never desync during IDLE."""

    def open(self, host: str = "", port: int = imaplib.IMAP4_SSL_PORT, timeout: Optional[float] = None) -> None:
        self.host = host
        self.port = port
        self.sock = self._create_socket(timeout)
        self.file = self.sock.makefile("rb", buffering=0)


def _clamp_socket_timeout(conn_obj: Any, deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("timed out")
    sock = getattr(conn_obj, "sock", None)
    if sock is not None:
        with contextlib.suppress(Exception):
            sock.settimeout(max(0.2, remaining))
    return remaining


def force_close_imap(imap: Optional[imaplib.IMAP4]) -> None:
    """Close an IMAP connection immediately without blocking on LOGOUT."""
    if imap is None:
        return
    with contextlib.suppress(Exception):
        sock = getattr(imap, "sock", None)
        if sock is not None:
            sock.settimeout(0.1)
    with contextlib.suppress(Exception):
        imap.shutdown()
    with contextlib.suppress(Exception):
        sock = getattr(imap, "sock", None)
        if sock is not None:
            sock.close()


def open_imap_connection(
    cfg: EmailConfig,
    *,
    timeout: float = DEFAULT_IO_TIMEOUT_SEC,
    unbuffered: bool = False,
) -> imaplib.IMAP4:
    """Open, secure, and authenticate a fresh isolated IMAP connection."""
    ssl_ctx = build_ssl_context(cfg.ca_bundle_path) if cfg.imap_security in ("ssl", "starttls") else None
    phase_deadline = time.monotonic() + max(0.2, float(timeout))
    imap: Optional[imaplib.IMAP4] = None
    try:
        if cfg.imap_security == "ssl":
            cls_ssl = _UnbufferedIMAP4_SSL if unbuffered else imaplib.IMAP4_SSL
            imap = cls_ssl(cfg.imap_host, cfg.imap_port, ssl_context=ssl_ctx, timeout=timeout)
        else:
            cls_plain = _UnbufferedIMAP4 if unbuffered else imaplib.IMAP4
            imap = cls_plain(cfg.imap_host, cfg.imap_port, timeout=timeout)
            if cfg.imap_security == "starttls":
                _clamp_socket_timeout(imap, phase_deadline)
                imap.starttls(ssl_context=ssl_ctx)
        _clamp_socket_timeout(imap, phase_deadline)
        typ, _dat = imap.login(cfg.username, cfg.password)
        if typ != "OK":
            raise imaplib.IMAP4.error("IMAP login failed")
        return imap
    except Exception as exc:
        force_close_imap(imap)
        safe_msg = _format_exc_redacted(exc, cfg.password)
        if isinstance(exc, imaplib.IMAP4.abort):
            raise imaplib.IMAP4.abort(safe_msg) from None
        if isinstance(exc, imaplib.IMAP4.error):
            raise imaplib.IMAP4.error(safe_msg) from None
        if safe_msg != str(exc):
            raise RuntimeError(safe_msg) from None
        raise


def close_imap_quietly(imap: Optional[imaplib.IMAP4], *, logout_timeout: float = 2.0) -> None:
    if imap is None:
        return
    try:
        sock = getattr(imap, "sock", None)
        if sock is not None:
            with contextlib.suppress(Exception):
                sock.settimeout(max(0.1, logout_timeout))
        imap.logout()
    except Exception:
        force_close_imap(imap)


def imap_supports_idle(imap: imaplib.IMAP4) -> bool:
    """Check whether the IMAP server advertises RFC 2177 IDLE capability (including post-login)."""
    caps = {
        c.decode("ascii", errors="ignore").upper() if isinstance(c, bytes) else str(c).upper()
        for c in (getattr(imap, "capabilities", ()) or ())
    }
    if "IDLE" in caps:
        return True
    try:
        typ, data = imap.capability()
        if typ == "OK" and data:
            for item in data:
                line = item.decode("ascii", errors="ignore") if isinstance(item, bytes) else str(item)
                if "IDLE" in line.upper().split():
                    return True
    except Exception:
        pass
    return False


def imap_select_folder(imap: imaplib.IMAP4, folder: str, *, readonly: bool = True) -> str:
    """Select/examine a folder (`readonly=True` by default) and return its UIDVALIDITY string."""
    quoted = quote_imap_mailbox(folder)
    typ, data = imap.select(quoted, readonly=readonly)
    if typ != "OK":
        detail = ""
        if data:
            first = data[0]
            detail = first.decode("utf-8", errors="replace") if isinstance(first, bytes) else str(first)
        op = "EXAMINE" if readonly else "SELECT"
        raise imaplib.IMAP4.error(f"Failed to {op} folder {folder!r}: {detail or typ}")

    _rt, uv_vals = imap.response("UIDVALIDITY")
    if uv_vals and uv_vals[0]:
        val = uv_vals[0]
        return val.decode("ascii", errors="ignore").strip() if isinstance(val, bytes) else str(val).strip()

    # Fallback via STATUS if server did not send UIDVALIDITY in SELECT untagged responses.
    try:
        st_typ, st_data = imap.status(quoted, "(UIDVALIDITY)")
        if st_typ == "OK" and st_data:
            for row in st_data:
                text = row.decode("ascii", errors="ignore") if isinstance(row, bytes) else str(row)
                m = re.search(r"UIDVALIDITY\s+(\d+)", text, re.IGNORECASE)
                if m:
                    return m.group(1)
    except Exception:
        pass
    return "0"


def imap_parse_uid_list(data: Sequence[Any]) -> List[int]:
    uids: List[int] = []
    for item in data or ():
        if not item:
            continue
        text = item.decode("ascii", errors="ignore") if isinstance(item, bytes) else str(item)
        for tok in text.split():
            if _UID_RE.fullmatch(tok):
                uids.append(int(tok))
    return sorted(set(uids))


def imap_fetch_raw_peek(imap: imaplib.IMAP4, uid: int) -> Optional[bytes]:
    """Fetch full RFC 822 message via BODY.PEEK[] (never sets \\Seen)."""
    typ, data = imap.uid("FETCH", str(uid), "(BODY.PEEK[])")
    if typ != "OK" or not data:
        return None
    for item in data:
        if isinstance(item, tuple) and len(item) >= 2 and isinstance(item[1], (bytes, bytearray)):
            return bytes(item[1])
    return None


def imap_fetch_headers_peek(imap: imaplib.IMAP4, uid: int) -> Optional[bytes]:
    """Fetch key message headers via BODY.PEEK[HEADER.FIELDS (...)] (never sets \\Seen)."""
    typ, data = imap.uid(
        "FETCH",
        str(uid),
        "(BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES X-YI-CONSOLE-BOT)])",
    )
    if typ == "OK" and data:
        for item in data:
            if isinstance(item, tuple) and len(item) >= 2 and isinstance(item[1], (bytes, bytearray)) and item[1]:
                return bytes(item[1])
    return imap_fetch_raw_peek(imap, uid)


def imap_mark_seen(imap: imaplib.IMAP4, uid: int) -> None:
    """Explicitly add the \\Seen flag to a message UID (only called when cfg.mark_seen is True)."""
    try:
        imap.uid("STORE", str(uid), "+FLAGS.SILENT", r"(\Seen)")
    except Exception as exc:
        sys.stderr.write(f"[email] warning: failed to mark UID {uid} as \\Seen: {exc}\n")
        sys.stderr.flush()


def imap_idle_wait(
    imap: imaplib.IMAP4,
    stop_event: threading.Event,
    *,
    renew_sec: float = IMAP_IDLE_RENEW_SEC,
) -> bool:
    """Enter RFC 2177 IDLE on the dedicated poller connection until new mail, renew timeout, or stop.

    Returns True if server signaled new mail (EXISTS/RECENT), False on renew timeout or stop.
    Raises `_IdleNotSupportedError` if the server rejects IDLE.
    """
    sock = imap.socket()
    if sock is None:
        raise ConnectionError("IMAP socket is closed")

    tag = imap._new_tag()
    if isinstance(tag, str):
        tag = tag.encode("ascii")

    # Wait for continuation `+ idling` before entering idle wait loop.
    prev_timeout = sock.gettimeout()
    sock.settimeout(DEFAULT_IO_TIMEOUT_SEC)
    saw_activity = False
    try:
        imap.send(tag + b" IDLE\r\n")
        while True:
            line = imap.readline()
            if not line:
                raise ConnectionError("IMAP server closed connection while entering IDLE")
            if line.startswith(b"+"):
                break
            if line.startswith(tag + b" "):
                imap.tagged_commands.pop(tag, None)
                upper = line.upper()
                if b" NO" in upper or b" BAD" in upper:
                    raise _IdleNotSupportedError(line.decode("ascii", errors="replace").strip())
                return False
            upper_line = line.upper()
            if b" EXISTS" in upper_line or b" RECENT" in upper_line:
                saw_activity = True
            elif b"* BYE" in upper_line:
                raise ConnectionError("IMAP server sent BYE before IDLE started")

        # Now idling: watch socket cleanly without poisoning SocketIO with socket timeouts.
        deadline = time.monotonic() + max(1.0, float(renew_sec))
        while not stop_event.is_set() and not saw_activity:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            pending_fn = getattr(sock, "pending", None)
            has_pending = bool(pending_fn and pending_fn() > 0)
            if not has_pending:
                wait_slice = min(0.2, remaining)
                readable, _, _ = select.select([sock], [], [], wait_slice)
                if not readable:
                    continue
            line = imap.readline()
            if not line:
                raise ConnectionError("IMAP IDLE connection closed by server")
            upper_line = line.upper()
            if b" EXISTS" in upper_line or b" RECENT" in upper_line:
                saw_activity = True
                break
            if b"* BYE" in upper_line:
                raise ConnectionError("IMAP server sent BYE during IDLE")
            if line.startswith(tag + b" "):
                imap.tagged_commands.pop(tag, None)
                return saw_activity

        # Terminate IDLE cleanly per RFC 2177.
        sock.settimeout(DEFAULT_IO_TIMEOUT_SEC)
        imap.send(b"DONE\r\n")
        while True:
            line = imap.readline()
            if not line:
                raise ConnectionError("IMAP server closed connection while finishing IDLE")
            if line.startswith(tag + b" "):
                imap.tagged_commands.pop(tag, None)
                break
            upper_line = line.upper()
            if b" EXISTS" in upper_line or b" RECENT" in upper_line:
                saw_activity = True
            elif b"* BYE" in upper_line:
                raise ConnectionError("IMAP server sent BYE while terminating IDLE")
        return saw_activity
    finally:
        with contextlib.suppress(Exception):
            sock.settimeout(prev_timeout)


# ---------- Background Poller / IDLE Sync Engine ----------


class ImapPoller:
    """Dedicated background IMAP ingestion engine owning its own private IMAP connection."""

    def __init__(
        self,
        connector: YcpConnector,
        store: EmailStateStore,
        *,
        idle_renew_sec: float = IMAP_IDLE_RENEW_SEC,
        poll_interval_override_sec: Optional[float] = None,
    ) -> None:
        self._conn = connector
        self._store = store
        self._idle_renew_sec = idle_renew_sec
        self._poll_interval_override_sec = poll_interval_override_sec
        self._stop_event = threading.Event()
        self._async_stop: Optional[asyncio.Event] = None
        self._task: Optional[asyncio.Task[None]] = None
        self._imap: Optional[imaplib.IMAP4] = None
        self._idle_disabled_for_server = False

    def stop(self) -> None:
        self._stop_event.set()
        if self._async_stop is not None:
            self._async_stop.set()

    def start(self) -> asyncio.Task[None]:
        if self._task is not None and not self._task.done():
            return self._task
        self._stop_event.clear()
        self._async_stop = asyncio.Event()
        self._task = asyncio.create_task(self.run_loop())
        return self._task

    def _sync_fetch_blocking(
        self,
        imap: imaplib.IMAP4,
        cfg: EmailConfig,
        saved_uv: Optional[str],
        saved_folder: str,
        saved_last_uid: int,
    ) -> Dict[str, Any]:
        """Run on poller thread using the poller's private IMAP connection."""
        uv = imap_select_folder(imap, cfg.folder, readonly=not cfg.mark_seen)

        # First startup or UIDVALIDITY/folder reset: record baseline without flooding historical mail.
        if saved_uv is None or saved_uv != uv or saved_folder != cfg.folder:
            typ, data = imap.uid("SEARCH", None, "ALL")
            all_uids = imap_parse_uid_list(data) if typ == "OK" else []
            highest = max(all_uids) if all_uids else 0
            return {
                "baseline_reset": True,
                "uidvalidity": uv,
                "highest_uid": highest,
                "messages": [],
            }

        # Incremental sync: search UIDs above saved_last_uid (and filter strictly in Python per RFC 3501).
        start_uid = saved_last_uid + 1
        typ, data = imap.uid("SEARCH", None, "UID", f"{start_uid}:*")
        if typ != "OK":
            typ, data = imap.uid("SEARCH", None, "ALL")
        candidate_uids = imap_parse_uid_list(data) if typ == "OK" else []
        new_uids = [u for u in candidate_uids if u > saved_last_uid]
        fetched: List[Tuple[int, bytes]] = []
        # Process up to 50 emails per cycle so cursor advances promptly and stays responsive.
        for uid in new_uids[:50]:
            raw = imap_fetch_raw_peek(imap, uid)
            if raw is not None:
                fetched.append((uid, raw))
        return {
            "baseline_reset": False,
            "uidvalidity": uv,
            "highest_uid": max(new_uids) if new_uids else saved_last_uid,
            "has_more": len(new_uids) > 50,
            "messages": fetched,
        }

    async def sync_once_with_connection(self, imap: imaplib.IMAP4, cfg: EmailConfig) -> bool:
        """Perform one incremental sync cycle on the poller's dedicated IMAP connection.

        Returns True if more new emails remain to be fetched immediately.
        """
        await self._store.ensure_loaded(self._conn)
        res = await asyncio.to_thread(
            self._sync_fetch_blocking,
            imap,
            cfg,
            self._store.uidvalidity,
            self._store.folder,
            self._store.last_uid,
        )

        if res["baseline_reset"]:
            self._store.clear_cached_uids()
            self._store.folder = cfg.folder
            self._store.uidvalidity = str(res["uidvalidity"])
            self._store.last_uid = int(res["highest_uid"])
            await self._store.save(self._conn)
            return False

        uv = str(res["uidvalidity"])
        messages: List[Tuple[int, bytes]] = res["messages"]
        dirty = False

        for uid, raw_bytes in messages:
            parsed = parse_email_message(
                raw_bytes,
                uid=uid,
                uidvalidity=uv,
                folder=cfg.folder,
                default_folder=cfg.folder,
                max_body_chars=cfg.max_body_chars,
            )

            # Self-loop protection:
            # 1) Message-ID matches our recently sent LRU -> skip.
            # 2) Sender is our own address AND carries X-Yi-Console-Bot header -> skip.
            # 3) Owner emailing themselves from a normal mail client (no X-Yi-Console-Bot) -> allowed & addressed=True!
            is_self_sender = bool(parsed.from_addr) and (parsed.from_addr.lower() == cfg.email_address.lower())
            skip_self_loop = self._store.has_sent_message_id(parsed.message_id) or (
                is_self_sender and parsed.is_bot_message
            )

            if not skip_self_loop:
                to_lower = {a.lower() for a in parsed.to_addrs}
                addressed = is_self_sender or (cfg.email_address.lower() in to_lower)
                channel_id = parsed.reply_to_addr or parsed.from_addr or cfg.email_address
                channel_name = (parsed.subject or "(No Subject)")[:200]

                self._store.record_thread(
                    thread_id=parsed.thread_id,
                    root_id=parsed.root_id,
                    message_id=parsed.message_id,
                    references=parsed.references,
                    subject=parsed.subject,
                    reply_to=channel_id,
                    sender=parsed.from_addr,
                    uid=uid,
                    folder=cfg.folder,
                )

                await self._conn.push_event(
                    event_id=parsed.event_id,
                    event_type="email.received",
                    thread_id=parsed.thread_id,
                    channel_id=channel_id,
                    channel_type="email",
                    channel_name=channel_name,
                    reply_to_id=parsed.in_reply_to,
                    is_thread_scoped=True,
                    sender_id=parsed.from_addr or "unknown",
                    sender_name=parsed.from_name or parsed.from_addr or "unknown",
                    sender_role="user",
                    addressed=addressed,
                    priority=parsed.priority,
                    text=parsed.formatted_text,
                    attachments=parsed.attachments,
                    occurred_at=parsed.occurred_at_ms,
                    meta={
                        "uid": uid,
                        "uidvalidity": uv,
                        "folder": cfg.folder,
                        "messageId": parsed.message_id,
                        "inReplyTo": parsed.in_reply_to,
                        "references": parsed.references,
                        "subject": parsed.subject,
                        "from": parsed.from_addr,
                        "replyTo": parsed.reply_to_addr,
                        "to": parsed.to_addrs,
                        "cc": parsed.cc_addrs,
                        "date": parsed.raw_date,
                    },
                )
                if cfg.mark_seen:
                    await asyncio.to_thread(imap_mark_seen, imap, uid)

            if uid > self._store.last_uid:
                self._store.last_uid = uid
                dirty = True

        if dirty:
            await self._store.save(self._conn)
        return bool(res.get("has_more"))

    async def sync_once_isolated(self, cfg: EmailConfig) -> None:
        """Convenience helper for tests and single-shot sync using an isolated IMAP connection."""
        imap = await asyncio.to_thread(open_imap_connection, cfg, timeout=DEFAULT_IO_TIMEOUT_SEC, unbuffered=True)
        try:
            await self.sync_once_with_connection(imap, cfg)
        finally:
            await asyncio.to_thread(close_imap_quietly, imap)

    async def run_loop(self) -> None:
        try:
            cfg = load_active_config()
        except ValueError as exc:
            await self._conn.report_status("degraded", f"Email connector configuration incomplete: {exc}")
            return

        backoff = 2.0
        while not self._stop_event.is_set():
            imap: Optional[imaplib.IMAP4] = None
            try:
                imap = await asyncio.to_thread(
                    open_imap_connection, cfg, timeout=DEFAULT_IO_TIMEOUT_SEC, unbuffered=True
                )
                self._imap = imap
                supports_idle = (
                    cfg.use_idle
                    and not self._idle_disabled_for_server
                    and await asyncio.to_thread(imap_supports_idle, imap)
                )
                mode = "IDLE" if supports_idle else f"poll/{cfg.poll_interval_sec}s"
                await self._conn.report_status(
                    "ok",
                    f"IMAP connected ({cfg.email_address} @ {cfg.imap_host}, folder={cfg.folder}, mode={mode})",
                )
                backoff = 2.0

                while not self._stop_event.is_set():
                    has_more = await self.sync_once_with_connection(imap, cfg)
                    if has_more:
                        continue

                    if supports_idle:
                        idle_done = threading.Event()

                        def _run_idle() -> bool:
                            try:
                                return imap_idle_wait(
                                    imap,
                                    self._stop_event,
                                    renew_sec=self._idle_renew_sec,
                                )
                            finally:
                                idle_done.set()

                        try:
                            await asyncio.to_thread(_run_idle)
                        except asyncio.CancelledError:
                            self._stop_event.set()
                            await asyncio.to_thread(idle_done.wait, 2.0)
                            raise
                        except _IdleNotSupportedError as idle_exc:
                            sys.stderr.write(
                                f"[email] IMAP IDLE rejected by server ({idle_exc}); falling back to polling\n"
                            )
                            sys.stderr.flush()
                            self._idle_disabled_for_server = True
                            supports_idle = False
                            await self._conn.report_status(
                                "ok",
                                f"IMAP connected ({cfg.email_address}, fallback mode=poll/{cfg.poll_interval_sec}s)",
                            )
                    else:
                        # Interval polling: wait poll_interval_sec (waking immediately on stop) and keep alive with NOOP.
                        wait_sec = (
                            self._poll_interval_override_sec
                            if self._poll_interval_override_sec is not None
                            else float(cfg.poll_interval_sec)
                        )
                        if self._async_stop is not None:
                            try:
                                await asyncio.wait_for(self._async_stop.wait(), timeout=wait_sec)
                            except asyncio.TimeoutError:
                                pass
                        else:
                            await asyncio.to_thread(self._stop_event.wait, wait_sec)
                        if self._stop_event.is_set():
                            break
                        await asyncio.to_thread(imap.noop)
            except asyncio.CancelledError:
                self._stop_event.set()
                raise
            except Exception as exc:
                safe_err = _format_exc_redacted(exc, cfg.password)
                sys.stderr.write(f"[email] IMAP loop error: {safe_err}\n")
                sys.stderr.flush()
                with contextlib.suppress(Exception):
                    await self._conn.report_status("degraded", f"Reconnecting IMAP: {safe_err[:140]}")
            finally:
                self._imap = None
                if imap is not None:
                    await asyncio.to_thread(close_imap_quietly, imap)

            if self._stop_event.is_set():
                break
            if self._async_stop is not None:
                try:
                    await asyncio.wait_for(self._async_stop.wait(), timeout=backoff)
                    break
                except asyncio.TimeoutError:
                    pass
            else:
                await asyncio.sleep(backoff)
            backoff = min(backoff * 2.0, 60.0)


poller = ImapPoller(conn, state_store)


# ---------- SMTP Outbound Delivery ----------


def _classify_smtp_error(exc: Exception, password: str) -> OutboxError:
    msg = _format_exc_redacted(exc, password)
    if isinstance(exc, smtplib.SMTPAuthenticationError):
        return OutboxError(f"SMTP authentication failed: {msg}", disposition="permanent")
    if isinstance(exc, smtplib.SMTPRecipientsRefused):
        codes = [code for code, _reason in exc.recipients.values()]
        disp = "permanent" if codes and all(500 <= int(c) < 600 for c in codes) else "retryable"
        return OutboxError(f"SMTP recipients refused: {msg}", disposition=disp)
    if isinstance(exc, smtplib.SMTPResponseException):
        code = int(getattr(exc, "smtp_code", 0) or 0)
        disp = "permanent" if 500 <= code < 600 else "retryable"
        return OutboxError(f"SMTP error ({code}): {msg}", disposition=disp)
    return OutboxError(f"SMTP delivery failed: {msg}", disposition="retryable")


def force_close_smtp(smtp: Optional[smtplib.SMTP]) -> None:
    """Close an SMTP connection immediately without blocking on QUIT."""
    if smtp is None:
        return
    with contextlib.suppress(Exception):
        sock = getattr(smtp, "sock", None)
        if sock is not None:
            sock.settimeout(0.1)
    with contextlib.suppress(Exception):
        smtp.close()


def _open_smtp_connection(cfg: EmailConfig, *, timeout: float = DEFAULT_IO_TIMEOUT_SEC) -> smtplib.SMTP:
    ssl_ctx = build_ssl_context(cfg.ca_bundle_path) if cfg.smtp_security in ("ssl", "starttls") else None
    phase_deadline = time.monotonic() + max(0.2, float(timeout))
    smtp: Optional[smtplib.SMTP] = None
    try:
        if cfg.smtp_security == "ssl":
            smtp = smtplib.SMTP_SSL(timeout=timeout, context=ssl_ctx)
        else:
            smtp = smtplib.SMTP(timeout=timeout)
        smtp._host = cfg.smtp_host
        code, msg = smtp.connect(cfg.smtp_host, cfg.smtp_port)
        if code != 220:
            raise smtplib.SMTPConnectError(code, msg)
        _clamp_socket_timeout(smtp, phase_deadline)
        smtp.ehlo()
        if cfg.smtp_security == "starttls":
            _clamp_socket_timeout(smtp, phase_deadline)
            smtp.starttls(context=ssl_ctx)
            _clamp_socket_timeout(smtp, phase_deadline)
            smtp.ehlo()
        _clamp_socket_timeout(smtp, phase_deadline)
        smtp.login(cfg.username, cfg.password)
        return smtp
    except Exception:
        force_close_smtp(smtp)
        raise


def close_smtp_quietly(smtp: Optional[smtplib.SMTP], *, quit_timeout: float = 2.0) -> None:
    if smtp is None:
        return
    try:
        sock = getattr(smtp, "sock", None)
        if sock is not None:
            with contextlib.suppress(Exception):
                sock.settimeout(max(0.1, quit_timeout))
        smtp.quit()
    except Exception:
        force_close_smtp(smtp)


def _send_smtp_blocking(
    cfg: EmailConfig,
    *,
    to_addrs: List[str],
    cc_addrs: List[str],
    subject: str,
    body: str,
    message_id: str,
    in_reply_to: Optional[str] = None,
    references: Sequence[str] = (),
) -> None:
    msg = email.message.EmailMessage()
    msg["From"] = cfg.email_address
    msg["To"] = ", ".join(to_addrs)
    if cc_addrs:
        msg["Cc"] = ", ".join(cc_addrs)
    msg["Subject"] = subject
    msg["Date"] = email.utils.formatdate(localtime=True)
    msg["Message-ID"] = message_id
    msg[BOT_HEADER_NAME] = BOT_HEADER_VALUE
    if in_reply_to:
        msg["In-Reply-To"] = in_reply_to
    if references:
        msg["References"] = " ".join(references)
    msg.set_content(body, subtype="plain", charset="utf-8")

    all_rcpts = list(to_addrs) + [a for a in cc_addrs if a.lower() not in {t.lower() for t in to_addrs}]
    smtp = _open_smtp_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        smtp.send_message(msg, from_addr=cfg.email_address, to_addrs=all_rcpts)
    finally:
        close_smtp_quietly(smtp)


async def send_email_outbound(
    cfg: EmailConfig,
    *,
    to_addrs: List[str],
    cc_addrs: List[str],
    subject: str,
    body: str,
    in_reply_to: Optional[str] = None,
    references: Sequence[str] = (),
    thread_id: Optional[str] = None,
    root_id: Optional[str] = None,
) -> str:
    """Validate headers strictly, send over SMTP, and persist Message-ID in bounded sent LRU."""
    if not cfg.smtp_host:
        raise OutboxError("SMTP host is not configured (`smtpHost` is required to send emails)", disposition="permanent")

    try:
        clean_from = validate_email_address(cfg.email_address, "emailAddress")
        clean_to = parse_recipient_list(to_addrs, "to", required=True)
        clean_cc = parse_recipient_list(cc_addrs, "cc", required=False)
        clean_subject = validate_header_value(subject, "subject")
        clean_in_reply_to = validate_message_id(in_reply_to, "In-Reply-To") if in_reply_to else None
        clean_refs = validate_references(list(references), "References") if references else []
        if clean_in_reply_to and clean_in_reply_to not in clean_refs:
            clean_refs.append(clean_in_reply_to)
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc

    domain = clean_from.split("@", 1)[1]
    msg_id = validate_message_id(email.utils.make_msgid(domain=domain), "Message-ID")

    # Record Message-ID before SMTP send so a fast IMAP IDLE echo is immediately recognized as self-sent.
    try:
        await state_store.ensure_loaded(conn)
    except Exception as exc:
        raise OutboxError(f"Failed to load persisted email state: {exc}", disposition="retryable") from exc
    state_store.record_sent_message_id(msg_id)
    try:
        await asyncio.to_thread(
            _send_smtp_blocking,
            cfg,
            to_addrs=clean_to,
            cc_addrs=clean_cc,
            subject=clean_subject,
            body=body,
            message_id=msg_id,
            in_reply_to=clean_in_reply_to,
            references=clean_refs,
        )
    except OutboxError:
        state_store.remove_sent_message_id(msg_id)
        raise
    except Exception as exc:
        state_store.remove_sent_message_id(msg_id)
        raise _classify_smtp_error(exc, cfg.password) from exc

    if thread_id:
        state_store.record_thread(
            thread_id=thread_id,
            root_id=root_id or (clean_refs[0] if clean_refs else msg_id),
            message_id=msg_id,
            references=clean_refs,
            subject=clean_subject,
            reply_to=clean_to[0],
            folder=cfg.folder,
        )
    await state_store.save(conn)
    return msg_id


def _ensure_re_subject(subject: str) -> str:
    clean = validate_header_value(subject, "subject")
    if not clean:
        return "Re: (No Subject)"
    if clean.lower().startswith("re:"):
        return clean
    return f"Re: {clean}"


def _format_confirm_email(bot_name: str, inter: Dict[str, Any], fallback_text: str) -> Tuple[str, str]:
    title = str(inter.get("title") or "Confirmation required").replace("\r", " ").replace("\n", " ").strip()
    summary = str(inter.get("summary") or fallback_text or "").strip()
    details = str(inter.get("details") or "").strip()
    inter_id = str(inter.get("interactionId") or "").strip()
    options = inter.get("options") or []

    lines: List[str] = []
    if summary:
        lines.append(summary)
    if details and details != summary:
        lines.append("")
        lines.append("Details:")
        lines.append(details)
    if isinstance(options, list) and options:
        lines.append("")
        lines.append("Options:")
        for opt in options:
            if isinstance(opt, dict):
                label = str(opt.get("label") or opt.get("id") or "").strip()
                if label:
                    lines.append(f"- {label}")
    if inter_id:
        lines.append("")
        lines.append(f"Interaction ID: {inter_id}")
    lines.append("Please review and respond in Yi Console.")

    subject = f"[{bot_name}] Confirmation required: {title}"[:200]
    return subject, "\n".join(lines).strip()


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> Optional[str]:
    try:
        cfg = load_active_config()
    except ValueError as exc:
        raise OutboxError(f"Invalid email configuration: {exc}", disposition="permanent") from exc

    if not cfg.smtp_host:
        raise OutboxError("SMTP host is not configured (`smtpHost` is required to send emails)", disposition="permanent")

    action = str(env.get("action") or "send").strip().lower()
    target = env.get("target") if isinstance(env.get("target"), dict) else {}
    payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
    meta = payload.get("meta") if isinstance(payload.get("meta"), dict) else {}
    bmeta = env.get("bindingMeta") if isinstance(env.get("bindingMeta"), dict) else {}
    bot_ref = env.get("bot") if isinstance(env.get("bot"), dict) else {}
    bot_name = str(bot_ref.get("name") or "Yi Bot").replace("\r", " ").replace("\n", " ").strip() or "Yi Bot"
    text = str(payload.get("text") or "")

    if action not in ("reply", "send", "notify", "confirm"):
        raise OutboxError(f"Email connector does not support outbox action {action!r}", disposition="permanent")

    try:
        await state_store.ensure_loaded(conn)
    except Exception as exc:
        raise OutboxError(f"Failed to load persisted email state: {exc}", disposition="retryable") from exc

    # Validate raw target/meta fields up front so CRLF/NUL injection is never silently bypassed.
    try:
        raw_thread_id = validate_no_crlf_nul(target.get("threadId") or "", "threadId").strip()
        raw_channel_id = validate_no_crlf_nul(target.get("channelId") or "", "channelId").strip()
        raw_reply_to_id = validate_no_crlf_nul(target.get("replyToId") or "", "replyToId").strip()
        raw_meta_to = meta.get("to")
        raw_meta_cc = meta.get("cc")
        raw_meta_subject = meta.get("subject")
        raw_meta_in_reply_to = meta.get("inReplyTo")
        raw_meta_refs = meta.get("references")

        if raw_meta_to is not None:
            if isinstance(raw_meta_to, str):
                validate_no_crlf_nul(raw_meta_to, "to")
            elif isinstance(raw_meta_to, (list, tuple)):
                for item in raw_meta_to:
                    validate_no_crlf_nul(item, "to")
            else:
                raise ValueError("to must be a string or list of email addresses")
        if raw_meta_subject is not None:
            validate_header_value(raw_meta_subject, "subject")
        if raw_meta_in_reply_to is not None:
            validate_no_crlf_nul(raw_meta_in_reply_to, "inReplyTo")
            if raw_meta_in_reply_to.strip():
                validate_message_id(raw_meta_in_reply_to, "inReplyTo")
        if raw_meta_refs is not None:
            validate_references(raw_meta_refs, "references")
        cc_addrs = parse_recipient_list(raw_meta_cc, "cc", required=False)
        raw_bmeta_rcpt = bmeta.get("defaultRecipient")
        bmeta_default_rcpt = (
            validate_no_crlf_nul(raw_bmeta_rcpt, "defaultRecipient").strip()
            if raw_bmeta_rcpt is not None
            else ""
        )
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc

    thread_meta = state_store.get_thread(raw_thread_id) if raw_thread_id else None

    if action == "reply":
        try:
            if raw_meta_to is not None and str(raw_meta_to).strip():
                to_addrs = parse_recipient_list(raw_meta_to, "to", required=True)
            elif raw_channel_id:
                to_addrs = parse_recipient_list(raw_channel_id, "channelId", required=True)
            elif thread_meta and thread_meta.get("replyTo"):
                to_addrs = parse_recipient_list(thread_meta["replyTo"], "replyTo", required=True)
            elif thread_meta and thread_meta.get("from"):
                to_addrs = parse_recipient_list(thread_meta["from"], "from", required=True)
            elif bmeta_default_rcpt:
                to_addrs = parse_recipient_list(bmeta_default_rcpt, "defaultRecipient", required=True)
            elif cfg.default_recipient:
                to_addrs = [cfg.default_recipient]
            else:
                to_addrs = [cfg.email_address]

            in_reply_to: Optional[str] = None
            if raw_meta_in_reply_to and str(raw_meta_in_reply_to).strip():
                in_reply_to = validate_message_id(raw_meta_in_reply_to, "inReplyTo")
            elif raw_reply_to_id and ("@" in raw_reply_to_id or raw_reply_to_id.startswith("<")):
                in_reply_to = validate_message_id(raw_reply_to_id, "replyToId")
            elif thread_meta and thread_meta.get("lastMessageId"):
                in_reply_to = validate_message_id(thread_meta["lastMessageId"], "lastMessageId")
            elif thread_meta and thread_meta.get("rootId"):
                in_reply_to = validate_message_id(thread_meta["rootId"], "rootId")
            elif raw_thread_id.startswith("email:") and "@" in raw_thread_id[6:]:
                in_reply_to = validate_message_id(raw_thread_id[6:], "threadId")

            refs: List[str] = []
            if raw_meta_refs is not None:
                refs = validate_references(raw_meta_refs, "references")
            elif thread_meta and thread_meta.get("references"):
                refs = validate_references(thread_meta["references"], "references")
            elif raw_thread_id.startswith("email:") and "@" in raw_thread_id[6:]:
                refs = [validate_message_id(raw_thread_id[6:], "threadId")]
            if in_reply_to and in_reply_to not in refs:
                refs.append(in_reply_to)

            if raw_meta_subject is not None and str(raw_meta_subject).strip():
                subject = _ensure_re_subject(str(raw_meta_subject))
            elif thread_meta and thread_meta.get("subject"):
                subject = _ensure_re_subject(str(thread_meta["subject"]))
            else:
                subject = "Re: (No Subject)"
        except ValueError as exc:
            raise OutboxError(str(exc), disposition="permanent") from exc

        root_id = _strip_angle_brackets(refs[0]) if refs else (_strip_angle_brackets(in_reply_to) if in_reply_to else "")
        return await send_email_outbound(
            cfg,
            to_addrs=to_addrs,
            cc_addrs=cc_addrs,
            subject=subject,
            body=text,
            in_reply_to=in_reply_to,
            references=refs,
            thread_id=raw_thread_id or (f"email:{root_id}" if root_id else None),
            root_id=root_id or None,
        )

    # action in ("send", "notify", "confirm")
    try:
        if raw_meta_to is not None and str(raw_meta_to).strip():
            to_addrs = parse_recipient_list(raw_meta_to, "to", required=True)
        elif raw_channel_id:
            if action == "send" or "@" in raw_channel_id or "<" in raw_channel_id or "," in raw_channel_id:
                to_addrs = parse_recipient_list(raw_channel_id, "channelId", required=True)
            elif bmeta_default_rcpt:
                to_addrs = parse_recipient_list(bmeta_default_rcpt, "defaultRecipient", required=True)
            elif cfg.default_recipient:
                to_addrs = [cfg.default_recipient]
            else:
                to_addrs = [cfg.email_address]
        elif bmeta_default_rcpt:
            to_addrs = parse_recipient_list(bmeta_default_rcpt, "defaultRecipient", required=True)
        elif cfg.default_recipient:
            to_addrs = [cfg.default_recipient]
        else:
            to_addrs = [cfg.email_address]

        if action == "confirm" and isinstance(payload.get("interaction"), dict):
            default_subject, body = _format_confirm_email(bot_name, payload["interaction"], text)
            subject = (
                validate_header_value(raw_meta_subject, "subject")
                if raw_meta_subject is not None and str(raw_meta_subject).strip()
                else default_subject
            )
        else:
            body = text
            if raw_meta_subject is not None and str(raw_meta_subject).strip():
                subject = validate_header_value(raw_meta_subject, "subject")
            else:
                subject = f"[{bot_name}] Notification" if action == "notify" else f"[{bot_name}] Message"

        in_reply_to = (
            validate_message_id(raw_meta_in_reply_to, "inReplyTo")
            if raw_meta_in_reply_to and str(raw_meta_in_reply_to).strip()
            else None
        )
        refs = validate_references(raw_meta_refs, "references") if raw_meta_refs is not None else []
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc

    return await send_email_outbound(
        cfg,
        to_addrs=to_addrs,
        cc_addrs=cc_addrs,
        subject=subject,
        body=body,
        in_reply_to=in_reply_to,
        references=refs,
    )


# ---------- Resources: context/read & media/fetch (Short-Lived Isolated IMAP) ----------


def _context_read_blocking(
    cfg: EmailConfig,
    *,
    thread_id: str,
    channel_id: str,
    cached_uids: Sequence[int],
    limit: int,
    cursor_offset: int,
) -> Dict[str, Any]:
    imap = open_imap_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        uv = imap_select_folder(imap, cfg.folder, readonly=True)
        uid_set = set(u for u in cached_uids if isinstance(u, int) and u > 0)

        root_term = ""
        if thread_id.startswith("email:"):
            root_term = thread_id[6:].strip()
        elif "@" in thread_id:
            root_term = _strip_angle_brackets(thread_id)

        if root_term and root_term.isascii() and not any(c in root_term for c in _FORBIDDEN_HEADER_CHARS):
            q_term = sanitize_imap_search_string(root_term, "threadId")
            for hdr_name in ("References", "Message-ID", "In-Reply-To"):
                try:
                    typ, data = imap.uid("SEARCH", None, "HEADER", hdr_name, q_term)
                    if typ == "OK":
                        uid_set.update(imap_parse_uid_list(data))
                except Exception:
                    continue
        elif not uid_set and channel_id and is_valid_email_address(channel_id):
            try:
                q_from = sanitize_imap_search_string(channel_id, "channelId")
                typ, data = imap.uid("SEARCH", None, "FROM", q_from)
                if typ == "OK":
                    uid_set.update(imap_parse_uid_list(data))
            except Exception:
                pass

        sorted_uids = sorted(uid_set)
        total = len(sorted_uids)
        if cursor_offset > 0:
            end = max(0, total - cursor_offset)
        else:
            end = total
        start = max(0, end - limit)
        page_uids = sorted_uids[start:end]
        next_cursor = str(total - start) if start > 0 else None

        messages: List[Dict[str, Any]] = []
        for uid in page_uids:
            raw = imap_fetch_raw_peek(imap, uid)
            if raw is None:
                continue
            parsed = parse_email_message(
                raw,
                uid=uid,
                uidvalidity=uv,
                folder=cfg.folder,
                default_folder=cfg.folder,
                max_body_chars=cfg.max_body_chars,
            )
            messages.append(
                {
                    "id": parsed.event_id,
                    "sender": {
                        "id": parsed.from_addr or "unknown",
                        "name": parsed.from_name or parsed.from_addr or "unknown",
                        "role": "bot" if parsed.is_bot_message else "user",
                    },
                    "occurredAt": parsed.occurred_at_ms,
                    "text": parsed.formatted_text,
                    "attachments": parsed.attachments,
                }
            )
        return {"messages": messages, "nextCursor": next_cursor}
    finally:
        close_imap_quietly(imap)


@conn.on_context
async def handle_context(params: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_active_config()
    thread_id = validate_no_crlf_nul(str(params.get("threadId") or ""), "threadId").strip()
    channel_id = validate_no_crlf_nul(str(params.get("channelId") or ""), "channelId").strip()
    if not thread_id and not channel_id:
        return {"messages": [], "nextCursor": None}
    try:
        limit = max(1, min(50, int(params.get("limit") or 20)))
    except (TypeError, ValueError):
        limit = 20
    cursor_offset = 0
    raw_cursor = params.get("cursor")
    if raw_cursor is not None and str(raw_cursor).strip():
        try:
            cursor_offset = max(0, int(str(raw_cursor).strip()))
        except ValueError:
            raise ValueError(f"Invalid context/read cursor: {raw_cursor!r}")

    await state_store.ensure_loaded(conn)
    thread_meta = state_store.get_thread(thread_id) if thread_id else None
    cached_uids = list(thread_meta.get("uids") or []) if thread_meta else []
    return await asyncio.to_thread(
        _context_read_blocking,
        cfg,
        thread_id=thread_id,
        channel_id=channel_id,
        cached_uids=cached_uids,
        limit=limit,
        cursor_offset=cursor_offset,
    )


def _parse_media_ref(fetch_ref: str, default_folder: str) -> Tuple[str, int, int]:
    raw = validate_no_crlf_nul(fetch_ref, "fetchRef").strip()
    if not raw:
        raise ValueError("fetchRef is required (expected '<uid>:<part_idx>')")
    folder = default_folder
    ref_body = raw
    if "|" in raw:
        folder_part, ref_body = raw.rsplit("|", 1)
        folder = validate_folder(folder_part, default_folder)
    if ":" not in ref_body:
        raise ValueError(f"Invalid fetchRef {fetch_ref!r} (expected '<uid>:<part_idx>')")
    uid_str, part_str = ref_body.split(":", 1)
    if not _UID_RE.fullmatch(uid_str) or not _PART_IDX_RE.fullmatch(part_str):
        raise ValueError(f"Invalid fetchRef {fetch_ref!r} (uid and part_idx must be integers)")
    return folder, int(uid_str), int(part_str)


def _media_fetch_blocking(cfg: EmailConfig, *, folder: str, uid: int, part_idx: int, max_bytes: int) -> Dict[str, Any]:
    imap = open_imap_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        imap_select_folder(imap, folder, readonly=True)
        raw = imap_fetch_raw_peek(imap, uid)
        if raw is None:
            raise ValueError(f"Email UID {uid} not found in folder {folder!r}")
        msg = email.message_from_bytes(raw)
        target_part: Optional[email.message.Message] = None
        for idx, part in enumerate(msg.walk()):
            if idx == part_idx:
                target_part = part
                break
        if target_part is None or target_part.is_multipart():
            raise ValueError(f"Attachment part {part_idx} not found in email UID {uid}")
        payload = target_part.get_payload(decode=True)
        if payload is None:
            raw_str = target_part.get_payload()
            payload = raw_str.encode("utf-8", errors="replace") if isinstance(raw_str, str) else b""
        size = len(payload)
        if size > max_bytes:
            raise ValueError(f"Attachment size ({size} bytes) exceeds limit ({max_bytes} bytes)")
        mime_type = (target_part.get_content_type() or "application/octet-stream").lower()
        ext = mimetypes.guess_extension(mime_type) or ""
        raw_fn = target_part.get_filename()
        file_name = sanitize_filename(decode_mime_header(raw_fn) if raw_fn else "", f"attachment-{part_idx}{ext}")
        return {
            "dataBase64": base64.b64encode(payload).decode("ascii"),
            "mimeType": mime_type,
            "fileName": file_name,
            "name": file_name,
            "size": size,
            "sizeBytes": size,
        }
    finally:
        close_imap_quietly(imap)


@conn.on_media
async def handle_media(params: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_active_config()
    fetch_ref = str(params.get("fetchRef") or "")
    folder, uid, part_idx = _parse_media_ref(fetch_ref, cfg.folder)

    raw_max = params.get("maxBytes")
    if raw_max is None:
        max_bytes = MAX_INLINE_MEDIA_BYTES
    else:
        if isinstance(raw_max, bool):
            raise ValueError("maxBytes must be a positive integer")
        max_bytes = int(raw_max)
        if max_bytes < 1:
            raise ValueError("maxBytes must be a positive integer")
        max_bytes = min(max_bytes, MAX_INLINE_MEDIA_BYTES)

    return await asyncio.to_thread(
        _media_fetch_blocking,
        cfg,
        folder=folder,
        uid=uid,
        part_idx=part_idx,
        max_bytes=max_bytes,
    )


# ---------- MCP Tools (Short-Lived Isolated IMAP & Validated SMTP) ----------


def parse_imap_list_item(item: Any) -> Optional[Dict[str, Any]]:
    """Parse one RFC 3501 LIST response item into `{name, displayName, delimiter, flags}`."""
    literal_name: Optional[str] = None
    if isinstance(item, tuple) and len(item) >= 2:
        prefix = item[0].decode("ascii", errors="replace") if isinstance(item[0], bytes) else str(item[0])
        literal_name = item[1].decode("utf-8", errors="replace") if isinstance(item[1], bytes) else str(item[1])
        line = prefix
    elif isinstance(item, bytes):
        line = item.decode("utf-8", errors="replace")
    elif isinstance(item, str):
        line = item
    else:
        return None

    m = _IMAP_LIST_RE.match(line.strip())
    if not m:
        return None
    flags = [f for f in m.group("flags").split() if f]
    raw_delim = m.group("delim")
    delimiter = None if raw_delim.upper() == "NIL" else raw_delim[1:-1].replace('\\"', '"').replace("\\\\", "\\")
    if literal_name is not None:
        raw_name = literal_name
    else:
        rest = m.group("name").strip()
        if rest.startswith('"') and rest.endswith('"') and len(rest) >= 2:
            raw_name = rest[1:-1].replace('\\"', '"').replace("\\\\", "\\")
        else:
            raw_name = rest
    if not raw_name:
        return None
    return {
        "name": raw_name,
        "displayName": decode_imap_utf7(raw_name),
        "delimiter": delimiter,
        "flags": flags,
    }


def _list_folders_blocking(cfg: EmailConfig) -> Dict[str, Any]:
    imap = open_imap_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        typ, data = imap.list()
        if typ != "OK":
            raise imaplib.IMAP4.error(f"IMAP LIST failed: {typ}")
        folders: List[Dict[str, Any]] = []
        for item in data or ():
            parsed = parse_imap_list_item(item)
            if parsed is not None:
                folders.append(parsed)
        return {"folders": folders}
    finally:
        close_imap_quietly(imap)


@conn.mcp_tool(
    name="email_list_folders",
    description="List available IMAP mailbox folders for the configured email account.",
    read_only=True,
    input_schema={"type": "object", "properties": {}},
)
async def tool_list_folders(_inp: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_active_config()
    return await asyncio.to_thread(_list_folders_blocking, cfg)


def _search_emails_blocking(
    cfg: EmailConfig,
    *,
    query: str,
    sender: str,
    subject: str,
    unseen: bool,
    since: str,
    folder: str,
    limit: int,
) -> Dict[str, Any]:
    criteria: List[str] = []
    client_filters: List[Tuple[str, str]] = []

    if unseen:
        criteria.append("UNSEEN")
    if since:
        criteria.extend(["SINCE", format_imap_since_date(since)])

    for key, val, field_name in (
        ("FROM", sender, "from"),
        ("SUBJECT", subject, "subject"),
        ("TEXT", query, "query"),
    ):
        if not val:
            continue
        validate_no_crlf_nul(val, field_name)
        if val.isascii():
            criteria.extend([key, sanitize_imap_search_string(val, field_name)])
        else:
            client_filters.append((key, val.lower()))

    if not criteria:
        criteria = ["ALL"]

    imap = open_imap_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        uv = imap_select_folder(imap, folder, readonly=True)
        typ, data = imap.uid("SEARCH", None, *criteria)
        if typ != "OK":
            raise imaplib.IMAP4.error(f"IMAP UID SEARCH failed: {typ}")
        all_uids = imap_parse_uid_list(data)

        # Newest emails first.
        descending = list(reversed(all_uids))
        need_full_body = any(k == "TEXT" for k, _ in client_filters)
        scan_cap = max(limit, 200) if client_filters else limit

        results: List[Dict[str, Any]] = []
        for uid in descending[:scan_cap]:
            raw = imap_fetch_raw_peek(imap, uid) if need_full_body else imap_fetch_headers_peek(imap, uid)
            if raw is None:
                continue
            parsed = parse_email_message(
                raw,
                uid=uid,
                uidvalidity=uv,
                folder=folder,
                default_folder=cfg.folder,
                max_body_chars=cfg.max_body_chars,
            )
            if client_filters:
                matched = True
                for fk, fv in client_filters:
                    if fk == "FROM" and fv not in f"{parsed.from_name} {parsed.from_addr}".lower():
                        matched = False
                        break
                    if fk == "SUBJECT" and fv not in parsed.subject.lower():
                        matched = False
                        break
                    if fk == "TEXT" and fv not in f"{parsed.subject}\n{parsed.body}".lower():
                        matched = False
                        break
                if not matched:
                    continue
            results.append(
                {
                    "uid": uid,
                    "folder": folder,
                    "messageId": parsed.message_id,
                    "threadId": parsed.thread_id,
                    "from": parsed.from_addr,
                    "fromName": parsed.from_name,
                    "to": parsed.to_addrs,
                    "subject": parsed.subject,
                    "date": parsed.raw_date,
                    "occurredAt": parsed.occurred_at_ms,
                }
            )
            if len(results) >= limit:
                break

        total_matched = len(results) if client_filters else len(all_uids)
        return {"folder": folder, "totalMatched": total_matched, "messages": results}
    finally:
        close_imap_quietly(imap)


@conn.mcp_tool(
    name="email_search",
    description="Search emails in an IMAP folder by query text, sender, subject, unread status, or date.",
    read_only=True,
    input_schema={
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Free-text search term matched against message text."},
            "from": {"type": "string", "description": "Sender address or display name filter."},
            "subject": {"type": "string", "description": "Subject substring filter."},
            "unseen": {"type": "boolean", "description": "Only match unread (UNSEEN) messages."},
            "since": {"type": "string", "description": "Match messages on or after date (YYYY-MM-DD or DD-Mon-YYYY)."},
            "folder": {"type": "string", "description": "Mailbox folder name (defaults to configured folder)."},
            "limit": {"type": "integer", "description": "Maximum number of results to return (1..50, default 20)."},
        },
    },
)
async def tool_search_emails(inp: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_active_config()
    query = validate_no_crlf_nul(str(inp.get("query") or ""), "query").strip()
    sender = validate_no_crlf_nul(str(inp.get("from") or ""), "from").strip()
    subject = validate_no_crlf_nul(str(inp.get("subject") or ""), "subject").strip()
    unseen = bool(inp.get("unseen", False))
    since = validate_no_crlf_nul(str(inp.get("since") or ""), "since").strip()
    folder = validate_folder(inp.get("folder"), cfg.folder)
    raw_limit = inp.get("limit")
    if raw_limit is None:
        limit = 20
    elif isinstance(raw_limit, bool):
        raise ValueError("limit must be an integer")
    else:
        limit = max(1, min(50, int(raw_limit)))

    return await asyncio.to_thread(
        _search_emails_blocking,
        cfg,
        query=query,
        sender=sender,
        subject=subject,
        unseen=unseen,
        since=since,
        folder=folder,
        limit=limit,
    )


def _read_email_blocking(cfg: EmailConfig, *, uid: int, folder: str) -> Dict[str, Any]:
    imap = open_imap_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        uv = imap_select_folder(imap, folder, readonly=True)
        raw = imap_fetch_raw_peek(imap, uid)
        if raw is None:
            raise ValueError(f"Email UID {uid} not found in folder {folder!r}")
        parsed = parse_email_message(
            raw,
            uid=uid,
            uidvalidity=uv,
            folder=folder,
            default_folder=cfg.folder,
            max_body_chars=cfg.max_body_chars,
        )
        return {
            "uid": uid,
            "folder": folder,
            "messageId": parsed.message_id,
            "inReplyTo": parsed.in_reply_to,
            "references": parsed.references,
            "threadId": parsed.thread_id,
            "from": parsed.from_addr,
            "fromName": parsed.from_name,
            "to": parsed.to_addrs,
            "cc": parsed.cc_addrs,
            "subject": parsed.subject,
            "date": parsed.raw_date,
            "occurredAt": parsed.occurred_at_ms,
            "body": parsed.body,
            "attachments": parsed.attachments,
        }
    finally:
        close_imap_quietly(imap)


@conn.mcp_tool(
    name="email_read",
    description="Read the full decoded body and attachment metadata of an email by IMAP UID without marking it seen.",
    read_only=True,
    input_schema={
        "type": "object",
        "properties": {
            "uid": {"type": "integer", "description": "IMAP UID of the email."},
            "folder": {"type": "string", "description": "Mailbox folder name (defaults to configured folder)."},
        },
        "required": ["uid"],
    },
)
async def tool_read_email(inp: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_active_config()
    raw_uid = inp.get("uid")
    if isinstance(raw_uid, bool) or raw_uid is None:
        raise ValueError("uid must be a positive integer")
    try:
        uid = int(raw_uid)
    except (TypeError, ValueError) as exc:
        raise ValueError("uid must be a positive integer") from exc
    if uid < 1:
        raise ValueError("uid must be a positive integer")
    folder = validate_folder(inp.get("folder"), cfg.folder)
    return await asyncio.to_thread(_read_email_blocking, cfg, uid=uid, folder=folder)


@conn.mcp_tool(
    name="email_send",
    description="Send a plain-text email over SMTP with optional CC and reply threading headers.",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "to": {"type": "string", "description": "Recipient email address (or comma-separated list)."},
            "subject": {"type": "string", "description": "Email subject line."},
            "body": {"type": "string", "description": "Plain-text email body."},
            "cc": {"type": "string", "description": "Optional CC recipient email address (or comma-separated list)."},
            "reply_to_message_id": {
                "type": "string",
                "description": "Optional RFC 5322 Message-ID to reply to (sets In-Reply-To and References).",
            },
        },
        "required": ["to", "subject", "body"],
    },
)
async def tool_send_email(inp: Dict[str, Any]) -> Dict[str, Any]:
    cfg = load_active_config()
    to_addrs = parse_recipient_list(inp.get("to"), "to", required=True)
    cc_addrs = parse_recipient_list(inp.get("cc"), "cc", required=False)
    subject = validate_header_value(inp.get("subject"), "subject")
    if not subject:
        raise ValueError("subject is required")
    body = str(inp.get("body") if inp.get("body") is not None else "")

    raw_reply_mid = inp.get("reply_to_message_id")
    if raw_reply_mid is None:
        raw_reply_mid = inp.get("replyToMessageId")
    in_reply_to: Optional[str] = None
    refs: List[str] = []
    if raw_reply_mid is not None:
        validate_no_crlf_nul(raw_reply_mid, "reply_to_message_id")
        if raw_reply_mid.strip():
            in_reply_to = validate_message_id(raw_reply_mid, "reply_to_message_id")
            refs = [in_reply_to]

    msg_id = await send_email_outbound(
        cfg,
        to_addrs=to_addrs,
        cc_addrs=cc_addrs,
        subject=subject,
        body=body,
        in_reply_to=in_reply_to,
        references=refs,
    )
    return {
        "sent": True,
        "messageId": msg_id,
        "to": to_addrs,
        "cc": cc_addrs,
        "subject": subject,
    }


# ---------- Lifecycle & `--check-config` CLI ----------


@conn.on_ready
async def on_ready() -> None:
    poller.start()


def _compute_check_config_imap_timeout(has_smtp: bool) -> float:
    return CHECK_CONFIG_STEP_TIMEOUT_SEC if has_smtp else CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC


def _compute_check_config_smtp_timeout(remaining_sec: float) -> Optional[float]:
    if remaining_sec < CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC:
        return None
    return min(CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC, remaining_sec)


def _run_phase_with_wall_clock_budget(
    fn: Any,
    *,
    budget_sec: float,
    on_timeout: Optional[Any] = None,
) -> Any:
    """Run a blocking probe step under a strict wall-clock ceiling (guards multi-IP DNS & stalled handshakes)."""
    result_box: List[Any] = []
    error_box: List[BaseException] = []
    done = threading.Event()

    def _worker() -> None:
        try:
            result_box.append(fn())
        except BaseException as exc:
            error_box.append(exc)
        finally:
            done.set()

    t = threading.Thread(target=_worker, daemon=True)
    t.start()
    if not done.wait(timeout=max(0.1, float(budget_sec))):
        if on_timeout is not None:
            with contextlib.suppress(Exception):
                on_timeout()
        raise TimeoutError("timed out")
    if error_box:
        raise error_box[0]
    return result_box[0] if result_box else None


def check_config_dict(raw_cfg: Optional[Dict[str, Any]] = None) -> Tuple[int, Dict[str, Any]]:
    """Validate config and verify live IMAP (+ optional SMTP) authentication without leaking secrets."""
    cfg_dict = raw_cfg if isinstance(raw_cfg, dict) else (conn.config if isinstance(conn.config, dict) else {})
    raw_password = str(cfg_dict.get("password") or os.environ.get("EMAIL_PASSWORD") or "")
    try:
        cfg = EmailConfig.from_dict(cfg_dict)
    except ValueError as exc:
        return 1, {"ok": False, "error": redact_secret(str(exc), raw_password)}

    deadline = time.monotonic() + CHECK_CONFIG_TOTAL_TIMEOUT_SEC
    imap_budget = _compute_check_config_imap_timeout(bool(cfg.smtp_host))
    imap_deadline = time.monotonic() + imap_budget
    active_imap: List[Optional[imaplib.IMAP4]] = [None]

    def _probe_imap() -> None:
        imap: Optional[imaplib.IMAP4] = None
        try:
            imap = open_imap_connection(cfg, timeout=imap_budget)
            active_imap[0] = imap
            _clamp_socket_timeout(imap, imap_deadline)
            imap_select_folder(imap, cfg.folder, readonly=not cfg.mark_seen)
        except Exception:
            force_close_imap(imap)
            active_imap[0] = None
            raise
        else:
            active_imap[0] = None
            close_imap_quietly(imap, logout_timeout=CHECK_CONFIG_LOGOUT_TIMEOUT_SEC)

    try:
        _run_phase_with_wall_clock_budget(
            _probe_imap,
            budget_sec=imap_budget,
            on_timeout=lambda: force_close_imap(active_imap[0]),
        )
    except Exception as exc:
        err = _format_exc_redacted(exc, cfg.password)
        return 1, {"ok": False, "error": f"IMAP connection or authentication failed: {err}"}

    if cfg.smtp_host:
        smtp_budget = _compute_check_config_smtp_timeout(deadline - time.monotonic())
        if smtp_budget is None:
            return 1, {
                "ok": False,
                "error": "SMTP connection or authentication failed: timed out (IMAP verification consumed the check timeout budget)",
            }
        active_smtp: List[Optional[smtplib.SMTP]] = [None]

        def _probe_smtp() -> None:
            smtp: Optional[smtplib.SMTP] = None
            try:
                smtp = _open_smtp_connection(cfg, timeout=smtp_budget)
                active_smtp[0] = smtp
            except Exception:
                force_close_smtp(smtp)
                active_smtp[0] = None
                raise
            else:
                active_smtp[0] = None
                close_smtp_quietly(smtp, quit_timeout=CHECK_CONFIG_LOGOUT_TIMEOUT_SEC)

        try:
            _run_phase_with_wall_clock_budget(
                _probe_smtp,
                budget_sec=smtp_budget,
                on_timeout=lambda: force_close_smtp(active_smtp[0]),
            )
        except Exception as exc:
            err = _format_exc_redacted(exc, cfg.password)
            return 1, {"ok": False, "error": f"SMTP connection or authentication failed: {err}"}
        return 0, {
            "ok": True,
            "detail": f"IMAP ({cfg.imap_host}, folder={cfg.folder}) and SMTP ({cfg.smtp_host}) credentials verified",
        }

    return 0, {
        "ok": True,
        "detail": f"IMAP ({cfg.imap_host}, folder={cfg.folder}) credentials verified (read-only; SMTP not configured)",
    }


def _check_config() -> int:
    code, result = check_config_dict(conn.config)
    print(json.dumps(result, ensure_ascii=False))
    return code


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        raise SystemExit(_check_config())
    try:
        asyncio.run(conn.run())
    finally:
        poller.stop()
