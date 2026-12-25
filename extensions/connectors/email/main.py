#!/usr/bin/env python3
"""Official Universal Email (IMAP / SMTP + Exchange EWS) Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- Foxmail-style 2-field setup (`emailAddress` + `password`) with automatic protocol and server
  discovery (built-in provider presets, MX allowlist, Exchange EWS + Autodiscover, Mozilla
  Autoconfig, and unauthenticated IMAP/SMTP banner probes).
- Native Microsoft Exchange Server (2013 / 2016 / 2019 / SE) support over EWS SOAP with pure-Python
  NTLMv2 + TLS Extended Protection (RFC 5929 Channel Binding / MIC) and HTTP Basic fallback.
- Anti-AD-lockout protection: Phase A probes use 0 password attempts, Phase B caps failed auth
  attempts at 2 via a shared AuthBudget, and runtime auth errors trigger a persistent credential
  latch (`status="error"`, 0 further mail-server calls until credentials change).
- Strictly isolated IMAP connections: one dedicated background IDLE/polling connection (with RFC
  2177 IDLE + 20-min renewal and NetEase RFC 2971 IMAP ID) and short-lived per-request connections
  for MCP tools, `context/read`, and `media/fetch`.
- Bounded persistent KV state (< 32 KiB) for per-folder UID/EWS watermarks, sent Message-ID LRU, and threads.
- Dynamic multi-folder & subfolder watching persisted in KV (`email_watch_rules_v1`) with live hot-reload.
- Exposes standard MCP server `email` (`email_list_folders`, `email_search`, `email_read`, `email_send`,
  `email_get_watch_folders`, `email_set_watch_folders`).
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
import hashlib
import imaplib
import io
import ipaddress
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
import urllib.parse
from collections import OrderedDict
from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
from html.parser import HTMLParser
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple

EMAIL_DIR = Path(__file__).resolve().parent
if str(EMAIL_DIR) not in sys.path:
    sys.path.insert(0, str(EMAIL_DIR))
SDK_DIR = EMAIL_DIR.parents[1] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from autodiscover import (  # noqa: E402
    AuthBudget,
    EwsCandidate,
    PhaseAResult,
    ProviderPreset,
    build_candidate_usernames,
    fetch_autodiscover_ews_url,
    is_blocked_discovered_host,
    lookup_provider_preset,
    needs_netease_imap_id,
    phase_a_discover_unauthenticated,
    provider_auth_hint_for,
    validate_discovered_https_url,
)
from ews import (  # noqa: E402
    EwsAuthError,
    EwsClient,
    EwsEmailMessage,
    EwsError,
    format_ews_datetime,
    parse_ews_datetime,
)
from ntlm import NtlmAuthError, NtlmError, NtlmHttpClient  # noqa: E402
from yi_connector import OutboxError, YcpConnector  # noqa: E402

PROMPT_HINT = """Universal Email (Exchange EWS / IMAP / SMTP) connector.
- Inbound emails arrive as `eventType: "email.received"`, `channelType: "email"`, and `isThreadScoped: true` with `thread.id = "email:<root-message-id>"`.
- Replies automatically set `In-Reply-To`, `References`, and `Re:` subjects from thread metadata.
- Attachments expose `fetchRef` (`<uid>:<part_idx>` for IMAP or `ews:<attachment_id>` for Exchange EWS) for `media/fetch`; thread history is available via `context/read`.
- Exposes a standard MCP server `email` (discover tools via `yi_mcp` `mcp_guide("email")`): `email_list_folders`, `email_search`, `email_read`, `email_send`, `email_get_watch_folders`, `email_set_watch_folders`.
- When the user asks to monitor additional mailbox folders, include/exclude subfolders, or inspect which folders trigger bot messages, use `email_get_watch_folders` and `email_set_watch_folders` (applies immediately without restart and persists across restarts).
"""

conn = YcpConnector(
    name="email",
    version="1.1.0",
    capabilities=[
        "inbox",
        "outbox",
        "mcp",
        "resources.context",
        "resources.media",
    ],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="email",
    mcp_description="Universal Email (Exchange EWS / IMAP / SMTP) MCP server (list folders, search/read/send emails, and manage watched folders)",
)

# 5.5 MiB raw (~7.33 MiB Base64), staying safely under the 8 MiB YCP WS message limit.
MAX_INLINE_MEDIA_BYTES = 11 * 512 * 1024
# Strictly bounded well below YCP's 64 KiB kv/set limit.
MAX_KV_STATE_BYTES = 28 * 1024
KV_STATE_KEY = "email_state_v1"
KV_DISCOVERED_KEY = "email_discovered_v1"
KV_AUTH_LATCH_KEY = "email_auth_latch_v1"
KV_WATCH_RULES_KEY = "email_watch_rules_v1"
MAX_WATCHED_FOLDERS = 10
MAX_EXCLUDED_FOLDERS = 50
MAX_FOLDER_CURSORS = 24
FOLDER_CATALOG_TTL_SEC = 300.0
BOT_HEADER_NAME = "X-Yi-Console-Bot"
BOT_HEADER_VALUE = "1"
IMAP_IDLE_RENEW_SEC = 20 * 60  # RFC 2177 recommends re-issuing IDLE before 29 min.
DEFAULT_IO_TIMEOUT_SEC = 20.0
# Explicit-host `--check-config` stays comfortably below 10s; auto-discovery mode uses up to 15s
# (safely below daemon's 18s `connectors.test` timeout).
CHECK_CONFIG_TOTAL_TIMEOUT_SEC = 9.5
CHECK_CONFIG_AUTO_TOTAL_TIMEOUT_SEC = 15.0
CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC = 8.5
CHECK_CONFIG_STEP_TIMEOUT_SEC = 4.5
CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC = 5.0
CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC = 0.8
CHECK_CONFIG_LOGOUT_TIMEOUT_SEC = 0.5
CHECK_CONFIG_TIMEOUT_SEC = CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC

MAX_SENT_IDS = 200
MAX_EWS_SEEN_IDS = 200
MAX_THREAD_ENTRIES = 120
MAX_REFS_PER_THREAD = 10
MAX_UIDS_PER_THREAD = 20
MAX_EWS_ITEMS_PER_THREAD = 5
MAX_SUBJECT_CACHE_CHARS = 200

AUTH_LATCH_STATUS_MSG = (
    "Authentication failed (invalid or expired password). Polling paused to prevent account lockout. "
    "Edit connector credentials and save to resume."
)
# Cooldown before re-verifying a single transient auth error on an already-authenticated session.
AUTH_TRANSIENT_RETRY_COOLDOWN_SEC = 30.0
# Minimum age (30 min, >= standard AD lockout observation window) before a manual restart/reconnect
# is permitted to run one recovery probe on unchanged credentials.
AUTH_LATCH_RESTART_PROBE_COOLDOWN_SEC = 1800.0
# Number of consecutive auth failures required to trip the persistent latch after prior success.
AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS = 2


class EmailAuthError(Exception):
    """Deterministic mail-server authentication failure (IMAP LOGIN NO, SMTP 535, EWS 401/403)."""

    def __init__(self, message: str, *, attempts: int = 1) -> None:
        super().__init__(message)
        self.attempts = max(0, int(attempts))


class EmailAuthBlockedError(EmailAuthError):
    """Local anti-lockout gate rejection (latched, single-flight probe in flight, or strike-1 cooldown).

    Zero mail-server requests were sent; callers must NOT record a new auth strike or trip the latch.
    """

    def __init__(self, message: str, *, retryable: bool = False, retry_after_sec: Optional[int] = None) -> None:
        super().__init__(message, attempts=0)
        self.retryable = retryable
        self.retry_after_sec = retry_after_sec


class _HandledAuthFailure(Exception):
    """Internal marker indicating an auth failure has already been recorded atomically in `auth_latch`."""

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


def _folder_cursor_key(folder: str) -> str:
    clean = str(folder or "INBOX").strip()
    if not clean or clean.lower() == "inbox":
        return "INBOX"
    return clean


def _ews_cursor_key(folder: str) -> str:
    clean = str(folder or "INBOX").strip()
    if not clean or clean.lower() == "inbox":
        return "INBOX"
    return clean.lower()


def parse_folder_list(
    raw: Any,
    *,
    field_name: str = "folder",
    allow_empty: bool = False,
    default: Sequence[str] = ("INBOX",),
) -> List[str]:
    """Parse a comma-separated string or list of folder names/paths, validated and deduplicated."""
    if raw is None:
        return [] if allow_empty else list(default)
    items: List[str] = []
    if isinstance(raw, str):
        validate_no_crlf_nul(raw, field_name)
        stripped = raw.strip()
        if not stripped:
            return [] if allow_empty else list(default)
        items = [seg.strip() for seg in stripped.split(",") if seg.strip()]
    elif isinstance(raw, (list, tuple)):
        for elem in raw:
            if elem is None:
                continue
            val = validate_no_crlf_nul(elem, field_name).strip()
            if val:
                items.append(val)
    else:
        raise ValueError(f"{field_name} must be a string or list of folder names")

    out: List[str] = []
    seen: set[str] = set()
    for item in items:
        clean = validate_folder(item)
        if clean.lower() == "inbox":
            clean = "INBOX"
        key = clean.lower()
        if key not in seen:
            seen.add(key)
            out.append(clean)
    if not out:
        return [] if allow_empty else list(default)
    return out


def _is_imap_noselect(entry: Dict[str, Any]) -> bool:
    flags = entry.get("flags") or []
    return any(str(f).strip().lower() == "\\noselect" for f in flags)


def _canonical_folder_name(entry: Dict[str, Any], *, protocol: str) -> str:
    flags_low = {str(f).strip().lower() for f in (entry.get("flags") or [])}
    raw_path = str(entry.get("path") or "").strip()
    raw_name = str(entry.get("name") or "").strip()
    raw_disp = str(entry.get("displayName") or "").strip()
    if "\\inbox" in flags_low or raw_path.lower() == "inbox" or raw_name.lower() == "inbox":
        return "INBOX"
    if protocol == "ews":
        return raw_path or raw_name or raw_disp
    return raw_path or raw_disp or raw_name


def resolve_folder_in_catalog(
    requested: str,
    catalog: Sequence[Dict[str, Any]],
    *,
    protocol: str,
) -> Optional[Dict[str, Any]]:
    """Resolve a user/AI-supplied folder name, path, displayName, or EWS folderId against live catalog."""
    clean = str(requested or "").strip()
    if not clean:
        return None
    low = clean.lower()

    if low == "inbox":
        for entry in catalog:
            flags_low = {str(f).strip().lower() for f in (entry.get("flags") or [])}
            if "\\inbox" in flags_low:
                return entry
        for entry in catalog:
            if str(entry.get("path") or entry.get("name") or "").strip().lower() == "inbox":
                return entry
        return None

    # Priority 1 (EWS): exact case-sensitive folderId match
    if protocol == "ews":
        for entry in catalog:
            fid = str(entry.get("folderId") or "").strip()
            if fid and fid == clean:
                return entry

    # Priority 2: exact hierarchical path (case-insensitive)
    for entry in catalog:
        epath = str(entry.get("path") or "").strip()
        if epath and epath.lower() == low:
            return entry

    # Priority 3: exact name (case-insensitive)
    for entry in catalog:
        ename = str(entry.get("name") or "").strip()
        if ename and ename.lower() == low:
            return entry

    # Priority 4: displayName (case-insensitive; must be unambiguous)
    disp_matches = [
        entry
        for entry in catalog
        if str(entry.get("displayName") or "").strip().lower() == low
    ]
    if len(disp_matches) == 1:
        return disp_matches[0]
    if len(disp_matches) > 1:
        paths = ", ".join(_canonical_folder_name(m, protocol=protocol) for m in disp_matches[:6])
        raise ValueError(f"Ambiguous folder name {clean!r}; specify the full path instead: {paths}")
    return None


def _collect_folder_descendants(
    root_entry: Dict[str, Any],
    catalog: Sequence[Dict[str, Any]],
    *,
    protocol: str,
) -> List[Dict[str, Any]]:
    """Return all descendant folders of `root_entry` sorted deterministically by canonical path."""
    root_canon = _canonical_folder_name(root_entry, protocol=protocol)
    root_canon_low = root_canon.lower()
    descendants: List[Dict[str, Any]] = []
    seen_keys: set[str] = set()

    if protocol == "ews":
        children_by_parent: Dict[str, List[Dict[str, Any]]] = {}
        for entry in catalog:
            pfid = str(entry.get("parentFolderId") or "").strip()
            if pfid:
                children_by_parent.setdefault(pfid, []).append(entry)
        root_fid = str(root_entry.get("folderId") or "").strip()
        if root_fid:
            queue: List[str] = [root_fid]
            visited_fids: set[str] = {root_fid}
            while queue:
                cur_fid = queue.pop(0)
                for child in children_by_parent.get(cur_fid, ()):
                    cfid = str(child.get("folderId") or "").strip()
                    ckey = _canonical_folder_name(child, protocol=protocol).lower()
                    if ckey and ckey != root_canon_low and ckey not in seen_keys:
                        seen_keys.add(ckey)
                        descendants.append(child)
                    if cfid and cfid not in visited_fids:
                        visited_fids.add(cfid)
                        queue.append(cfid)
        # Path-prefix fallback when parentFolderId is omitted (e.g. minimal mock or alternate root).
        prefix = root_canon_low + "/"
        for entry in catalog:
            ckey = _canonical_folder_name(entry, protocol=protocol).lower()
            if ckey.startswith(prefix) and ckey not in seen_keys:
                seen_keys.add(ckey)
                descendants.append(entry)
    else:
        default_delim = str(root_entry.get("delimiter") or "/")
        for entry in catalog:
            delim = str(entry.get("delimiter") or default_delim or "/")
            if not delim:
                continue
            ckey = _canonical_folder_name(entry, protocol=protocol).lower()
            if ckey.startswith(root_canon_low + delim.lower()) and ckey not in seen_keys:
                seen_keys.add(ckey)
                descendants.append(entry)

    descendants.sort(key=lambda e: _canonical_folder_name(e, protocol=protocol).lower())
    return descendants


def expand_watch_folders(
    base_folders: Sequence[str],
    *,
    include_subfolders: bool,
    exclude_folders: Sequence[str],
    catalog: Optional[Sequence[Dict[str, Any]]],
    protocol: str,
    max_folders: Optional[int] = MAX_WATCHED_FOLDERS,
) -> Tuple[List[str], bool]:
    """Expand base watch folders + optional subfolders minus exclusions into an ordered pollable list.

    Returns `(effective_folders, truncated)`.
    """
    cleaned_base = parse_folder_list(list(base_folders), allow_empty=True, default=())
    if not cleaned_base:
        cleaned_base = ["INBOX"]

    if not include_subfolders and not exclude_folders and catalog is None:
        if max_folders is not None and len(cleaned_base) > max_folders:
            return cleaned_base[:max_folders], True
        return cleaned_base, False

    cat = list(catalog or ())
    base_resolved: List[Tuple[str, Optional[Dict[str, Any]]]] = []
    base_keys: set[str] = set()
    for bf in cleaned_base:
        entry = resolve_folder_in_catalog(bf, cat, protocol=protocol) if cat else None
        canon = _canonical_folder_name(entry, protocol=protocol) if entry is not None else bf
        base_resolved.append((canon, entry))
        base_keys.add(canon.lower())

    excluded_keys: set[str] = set()
    for ex in exclude_folders:
        ex_clean = str(ex or "").strip()
        if not ex_clean:
            continue
        ex_entry = resolve_folder_in_catalog(ex_clean, cat, protocol=protocol) if cat else None
        if ex_entry is not None:
            ex_canon = _canonical_folder_name(ex_entry, protocol=protocol)
            ex_key = ex_canon.lower()
            excluded_keys.add(ex_key)
            # Exclude descendants of excluded folders unless explicitly re-included via base_folders
            # (or under a more specific explicitly included base folder when include_subfolders is enabled).
            if ex_key not in base_keys:
                ex_desc = _collect_folder_descendants(ex_entry, cat, protocol=protocol)
                protected_keys: set[str] = set(base_keys)
                if include_subfolders:
                    for desc in ex_desc:
                        if _canonical_folder_name(desc, protocol=protocol).lower() in base_keys:
                            for sub_desc in _collect_folder_descendants(desc, cat, protocol=protocol):
                                protected_keys.add(_canonical_folder_name(sub_desc, protocol=protocol).lower())
                for desc in ex_desc:
                    dkey = _canonical_folder_name(desc, protocol=protocol).lower()
                    if dkey not in protected_keys:
                        excluded_keys.add(dkey)
        else:
            excluded_keys.add(ex_clean.lower())

    effective: List[str] = []
    seen_eff: set[str] = set()

    def _add_if_eligible(canon: str, entry: Optional[Dict[str, Any]]) -> None:
        key = canon.lower()
        if not canon or key in seen_eff or key in excluded_keys:
            return
        if protocol == "imap" and entry is not None and _is_imap_noselect(entry):
            return
        seen_eff.add(key)
        effective.append(canon)

    for canon, entry in base_resolved:
        _add_if_eligible(canon, entry)
        if include_subfolders and entry is not None:
            for desc in _collect_folder_descendants(entry, cat, protocol=protocol):
                _add_if_eligible(_canonical_folder_name(desc, protocol=protocol), desc)

    if max_folders is not None and len(effective) > max_folders:
        return effective[:max_folders], True
    return effective, False


def _format_watched_folders_status(folders: Sequence[str]) -> str:
    clean = [str(f) for f in folders if str(f).strip()]
    if not clean:
        return "folder=INBOX"
    if len(clean) == 1:
        return f"folder={clean[0]}"
    if len(clean) <= 3:
        return f"folders={', '.join(clean)}"
    return f"folders={', '.join(clean[:3])} (+{len(clean) - 3} more)"


def sanitize_filename(name: Optional[str], fallback: str) -> str:
    if not name:
        return fallback
    cleaned = name.replace("\r", "").replace("\n", "").replace("\x00", "").strip()
    cleaned = cleaned.replace("/", "_").replace("\\", "_")
    return cleaned or fallback


def _is_already_imap_utf7_encoded(folder: str) -> bool:
    """Return True if an ASCII mailbox string is already valid RFC 3501 Modified UTF-7 containing '&'."""
    if not folder.isascii() or "&" not in folder:
        return False
    decoded = decode_imap_utf7(folder)
    if decoded == folder:
        return False
    return encode_imap_utf7(decoded) == folder


def quote_imap_mailbox(folder: str) -> str:
    """Encode and quote an IMAP mailbox name safely for SELECT / STATUS commands."""
    validate_folder(folder)
    if _is_already_imap_utf7_encoded(folder):
        encoded = folder
    else:
        encoded = encode_imap_utf7(folder)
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


def validate_protocol(raw: Any, default: str = "auto") -> str:
    if raw is None or (isinstance(raw, str) and not raw.strip()):
        return default
    val = str(raw).strip().lower()
    if val not in ("auto", "imap", "ews"):
        raise ValueError(f"protocol must be one of 'auto', 'imap', or 'ews', got {raw!r}")
    return val


def validate_ews_auth(raw: Any, default: str = "auto") -> str:
    if raw is None or (isinstance(raw, str) and not raw.strip()):
        return default
    val = str(raw).strip().lower()
    if val not in ("auto", "ntlm", "basic"):
        raise ValueError(f"ewsAuth must be one of 'auto', 'ntlm', or 'basic', got {raw!r}")
    return val


def _is_loopback_host(host: str) -> bool:
    h = str(host or "").strip().lower().rstrip(".")
    if h == "localhost":
        return True
    try:
        ip = ipaddress.ip_address(h)
        return bool(ip.is_loopback)
    except ValueError:
        return False


def validate_explicit_ews_url(raw: Any, field_name: str = "ewsUrl") -> str:
    """Validate an explicit Exchange EWS URL (https:// required; http:// allowed on loopback for tests)."""
    text = validate_no_crlf_nul(raw, field_name).strip()
    if not text:
        return ""
    if any(ch.isspace() for ch in text):
        raise ValueError(f"{field_name} must not contain whitespace")
    parsed = urllib.parse.urlparse(text)
    scheme = parsed.scheme.lower()
    if scheme not in ("https", "http"):
        raise ValueError(f"{field_name} must use https:// (got {text!r})")
    if parsed.username is not None or parsed.password is not None or "@" in parsed.netloc:
        raise ValueError(f"{field_name} must not contain embedded credentials")
    if parsed.params or parsed.query or parsed.fragment:
        raise ValueError(f"{field_name} must not contain query parameters or fragments")
    host = (parsed.hostname or "").strip().lower()
    if not host:
        raise ValueError(f"{field_name} is missing a valid hostname")
    if scheme == "http" and not _is_loopback_host(host):
        raise ValueError(f"{field_name} must use https:// for non-local Exchange servers")
    port = parsed.port
    host_fmt = f"[{host}]" if ":" in host else host
    path = parsed.path or "/EWS/Exchange.asmx"
    return f"{scheme}://{host_fmt}" + (f":{port}" if port is not None else "") + path


@dataclass
class EmailConfig:
    email_address: str
    username: str
    password: str
    imap_host: str = ""
    imap_port: int = 993
    imap_security: str = "ssl"
    smtp_host: str = ""
    smtp_port: int = 465
    smtp_security: str = "ssl"
    protocol: str = "auto"
    ews_url: str = ""
    ews_auth: str = "auto"
    folder: str = "INBOX"
    folders: List[str] = field(default_factory=lambda: ["INBOX"])
    include_subfolders: bool = False
    poll_interval_sec: int = 30
    use_idle: bool = True
    mark_seen: bool = False
    default_recipient: str = ""
    ca_bundle_path: str = ""
    max_body_chars: int = 16000
    explicit_username: bool = False
    explicit_imap_host: bool = False
    explicit_smtp_host: bool = False
    explicit_ews_url: bool = False
    needs_imap_id: bool = False

    @property
    def is_explicit_mode(self) -> bool:
        return bool(self.explicit_imap_host or self.explicit_ews_url)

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
        raw_password = _get("password", "EMAIL_PASSWORD", "")

        missing: List[str] = []
        if not isinstance(raw_email, str) or not raw_email.strip():
            missing.append("emailAddress")
        if not isinstance(raw_password, str) or not raw_password:
            missing.append("password")
        if missing:
            raise ValueError(f"Missing required field(s): {', '.join(missing)}")

        email_address = validate_email_address(raw_email, "emailAddress")
        password = validate_no_crlf_nul(raw_password, "password")

        protocol = validate_protocol(_get("protocol", "EMAIL_PROTOCOL", "auto"), "auto")
        ews_auth = validate_ews_auth(_get("ewsAuth", "EMAIL_EWS_AUTH", "auto"), "auto")

        raw_ews_url = _get("ewsUrl", "EMAIL_EWS_URL", "")
        ews_url = validate_explicit_ews_url(raw_ews_url, "ewsUrl") if raw_ews_url else ""

        raw_imap_host = _get("imapHost", "EMAIL_IMAP_HOST", "")
        imap_host = validate_hostname(raw_imap_host, "imapHost") if raw_imap_host else ""

        raw_smtp_host = _get("smtpHost", "EMAIL_SMTP_HOST", "")
        smtp_host = validate_hostname(raw_smtp_host, "smtpHost") if raw_smtp_host else ""

        # Reject contradictory explicit protocol + host combinations.
        if protocol == "imap" and ews_url:
            raise ValueError("Cannot set ewsUrl when protocol is set to 'imap'")
        if protocol == "ews" and (imap_host or smtp_host):
            raise ValueError("Cannot set imapHost or smtpHost when protocol is set to 'ews'")
        if ews_url and imap_host:
            raise ValueError("Cannot configure both ewsUrl and imapHost simultaneously")

        raw_username = _get("username", "EMAIL_USERNAME", "")
        explicit_username = bool(raw_username and str(raw_username).strip())
        username = validate_no_crlf_nul(raw_username, "username").strip() if explicit_username else email_address

        explicit_imap_host = bool(imap_host)
        explicit_smtp_host = bool(smtp_host)
        explicit_ews_url = bool(ews_url)

        # Avoid the frontend `schemaDefaults()` trap: only bind configured imapPort/imapSecurity when
        # imapHost is explicitly provided (and smtpPort/smtpSecurity only when smtpHost is provided).
        if explicit_imap_host:
            imap_security = validate_security(_get("imapSecurity", "EMAIL_IMAP_SECURITY", "ssl"), "imapSecurity", "ssl")
            default_imap_port = 993 if imap_security == "ssl" else 143
            imap_port = validate_port(_get("imapPort", "EMAIL_IMAP_PORT", None), "imapPort", default_imap_port)
        else:
            imap_security = "ssl"
            imap_port = 993

        if explicit_smtp_host:
            smtp_security = validate_security(_get("smtpSecurity", "EMAIL_SMTP_SECURITY", "ssl"), "smtpSecurity", "ssl")
            default_smtp_port = 465 if smtp_security == "ssl" else (587 if smtp_security == "starttls" else 25)
            smtp_port = validate_port(_get("smtpPort", "EMAIL_SMTP_PORT", None), "smtpPort", default_smtp_port)
        else:
            smtp_security = "ssl"
            smtp_port = 465

        folders = parse_folder_list(_get("folder", "EMAIL_FOLDER", "INBOX"), field_name="folder", default=("INBOX",))
        if len(folders) > MAX_WATCHED_FOLDERS:
            raise ValueError(f"folder list cannot exceed {MAX_WATCHED_FOLDERS} folders (got {len(folders)})")
        folder = folders[0]

        raw_inc_sub = _get("includeSubfolders", "EMAIL_INCLUDE_SUBFOLDERS", False)
        include_subfolders = (
            raw_inc_sub
            if isinstance(raw_inc_sub, bool)
            else str(raw_inc_sub).strip().lower() in ("1", "true", "yes")
        )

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
            protocol=protocol,
            ews_url=ews_url,
            ews_auth=ews_auth,
            folder=folder,
            folders=folders,
            include_subfolders=include_subfolders,
            poll_interval_sec=poll_sec,
            use_idle=use_idle,
            mark_seen=mark_seen,
            default_recipient=default_recipient,
            ca_bundle_path=ca_bundle_path,
            max_body_chars=max_body_chars,
            explicit_username=explicit_username,
            explicit_imap_host=explicit_imap_host,
            explicit_smtp_host=explicit_smtp_host,
            explicit_ews_url=explicit_ews_url,
            needs_imap_id=needs_netease_imap_id(imap_host),
        )


def load_active_config() -> EmailConfig:
    return EmailConfig.from_dict(conn.config)


def discovery_config_fingerprint(cfg: EmailConfig) -> str:
    """Stable hash of non-secret connection settings for caching auto-discovered endpoints."""
    key = [
        cfg.email_address.lower(),
        cfg.username if cfg.explicit_username else "",
        cfg.protocol,
        cfg.ews_url,
        cfg.ews_auth,
        cfg.imap_host.lower(),
        cfg.imap_port if cfg.explicit_imap_host else 0,
        cfg.imap_security if cfg.explicit_imap_host else "",
        cfg.smtp_host.lower(),
        cfg.smtp_port if cfg.explicit_smtp_host else 0,
        cfg.smtp_security if cfg.explicit_smtp_host else "",
        cfg.ca_bundle_path,
    ]
    return hashlib.sha256(json.dumps(key, separators=(",", ":")).encode("utf-8")).hexdigest()


def credential_fingerprint(cfg: EmailConfig) -> str:
    """Non-plaintext hash of credentials + endpoint settings for persistent AD lockout latch."""
    key = [
        cfg.email_address.lower(),
        cfg.username if cfg.explicit_username else "",
        cfg.password,
        cfg.protocol,
        cfg.ews_url,
        cfg.ews_auth,
        cfg.imap_host.lower(),
        cfg.imap_port if cfg.explicit_imap_host else 0,
        cfg.imap_security if cfg.explicit_imap_host else "",
        cfg.smtp_host.lower(),
        cfg.smtp_port if cfg.explicit_smtp_host else 0,
        cfg.smtp_security if cfg.explicit_smtp_host else "",
    ]
    return hashlib.sha256(json.dumps(key, separators=(",", ":")).encode("utf-8")).hexdigest()


@dataclass
class ResolvedEndpoint:
    protocol: str  # "imap" or "ews"
    username: str
    ews_url: str = ""
    ews_auth: str = "auto"
    imap_host: str = ""
    imap_port: int = 993
    imap_security: str = "ssl"
    smtp_host: str = ""
    smtp_port: int = 465
    smtp_security: str = "ssl"
    needs_imap_id: bool = False
    source: str = "explicit"

    def to_dict(self) -> Dict[str, Any]:
        return {
            "protocol": self.protocol,
            "username": self.username,
            "ewsUrl": self.ews_url,
            "ewsAuth": self.ews_auth,
            "imapHost": self.imap_host,
            "imapPort": self.imap_port,
            "imapSecurity": self.imap_security,
            "smtpHost": self.smtp_host,
            "smtpPort": self.smtp_port,
            "smtpSecurity": self.smtp_security,
            "needsImapId": self.needs_imap_id,
            "source": self.source,
        }

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> Optional["ResolvedEndpoint"]:
        if not isinstance(data, dict):
            return None
        proto = str(data.get("protocol") or "").strip().lower()
        user = str(data.get("username") or "").strip()
        if proto not in ("imap", "ews") or not user:
            return None
        if proto == "ews":
            raw_url = str(data.get("ewsUrl") or "").strip()
            try:
                safe_url = validate_discovered_https_url(raw_url, check_dns=False)
            except ValueError:
                return None
            return cls(
                protocol="ews",
                username=user,
                ews_url=safe_url,
                ews_auth=validate_ews_auth(data.get("ewsAuth"), "auto"),
                source=str(data.get("source") or "cached"),
            )
        imap_host = str(data.get("imapHost") or "").strip()
        if not imap_host or is_blocked_discovered_host(imap_host):
            return None
        smtp_host = str(data.get("smtpHost") or "").strip()
        if smtp_host and is_blocked_discovered_host(smtp_host):
            smtp_host = ""
        try:
            imap_sec = validate_security(data.get("imapSecurity"), "imapSecurity", "ssl")
            imap_port = validate_port(data.get("imapPort"), "imapPort", 993 if imap_sec == "ssl" else 143)
            smtp_sec = validate_security(data.get("smtpSecurity"), "smtpSecurity", "ssl")
            smtp_port = validate_port(data.get("smtpPort"), "smtpPort", 465 if smtp_sec == "ssl" else 587)
        except ValueError:
            return None
        if imap_sec == "none" or (smtp_host and smtp_sec == "none"):
            return None
        return cls(
            protocol="imap",
            username=user,
            imap_host=imap_host,
            imap_port=imap_port,
            imap_security=imap_sec,
            smtp_host=smtp_host,
            smtp_port=smtp_port,
            smtp_security=smtp_sec,
            needs_imap_id=bool(data.get("needsImapId")) or needs_netease_imap_id(imap_host),
            source=str(data.get("source") or "cached"),
        )


def cfg_with_endpoint(cfg: EmailConfig, ep: ResolvedEndpoint) -> EmailConfig:
    """Return an EmailConfig copy populated with the resolved runtime endpoint."""
    return replace(
        cfg,
        protocol=ep.protocol,
        username=ep.username or cfg.username,
        ews_url=ep.ews_url,
        ews_auth=ep.ews_auth or cfg.ews_auth,
        imap_host=ep.imap_host,
        imap_port=ep.imap_port,
        imap_security=ep.imap_security,
        smtp_host=ep.smtp_host,
        smtp_port=ep.smtp_port,
        smtp_security=ep.smtp_security,
        needs_imap_id=ep.needs_imap_id or needs_netease_imap_id(ep.imap_host),
    )


def _ews_ssl_context_for(cfg: EmailConfig, ews_url: str) -> Optional[ssl.SSLContext]:
    if ews_url.lower().startswith("https://"):
        return build_ssl_context(cfg.ca_bundle_path)
    return None


def make_ews_client(cfg: EmailConfig) -> EwsClient:
    """Construct a short-lived or poller-owned EwsClient from an already-resolved EWS EmailConfig."""
    if not cfg.ews_url:
        raise EwsError("Exchange EWS URL is not configured", permanent=True)
    return EwsClient(
        cfg.ews_url,
        username=cfg.username,
        password=cfg.password,
        auth_mode=cfg.ews_auth,
        ssl_context=_ews_ssl_context_for(cfg, cfg.ews_url),
        secret_redactor=lambda s: redact_secret(s, cfg.password),
    )


def _current_config_updated_at() -> str:
    return os.environ.get("YCP_CONFIG_UPDATED_AT", "").strip()


def _parse_positive_int(raw: str) -> Optional[int]:
    s = str(raw or "").strip()
    if not s or not s.isascii() or not s.isdigit():
        return None
    val = int(s)
    return val if val > 0 else None


def _should_unlock_by_updated_at(saved_updated_at: str, latched_at_sec: int, cur_updated_at: str) -> bool:
    """Return True strictly when connector config was explicitly re-saved AFTER the latch tripped."""
    cur_ms = _parse_positive_int(cur_updated_at)
    if cur_ms is None:
        return False
    saved_ms = _parse_positive_int(saved_updated_at)
    if saved_ms is not None:
        return cur_ms > saved_ms
    if latched_at_sec > 0:
        # Legacy v1 latch rows (or corrupt saved timestamp) have second-precision `at`;
        # require cur_ms strictly after that whole second to avoid same-second false unlocks.
        return cur_ms >= (latched_at_sec + 1) * 1000
    return False


class AuthLatch:
    """Persistent anti-lockout circuit breaker latching on invalid/expired mail credentials.

    Balances strict AD account-lockout protection with resilience against transient Exchange/IMAP
    auth blips:
    - Never-succeeded credentials are single-flight gated and latch immediately on the 1st auth error.
    - Previously authenticated sessions tolerate 1 transient auth error (closing keep-alive sockets,
      reporting `degraded`, blocking concurrent callers during cooldown, and re-verifying once via a
      single-flight probe) and latch on the 2nd consecutive failure (strictly <= 2 attempts, well
      below AD lockout thresholds).
    - Keep-alive poll ticks (`fresh_auth=False`) NEVER clear an active latch or reset pending strikes,
      and success on one protocol service (e.g. `imap`) cannot reset a strike recorded on another
      service (e.g. `smtp`).
    - Explicitly saving connector settings in UI (monotonically increasing `YCP_CONFIG_UPDATED_AT`,
      never bumped by enable/disable toggles or token rotation) or changing credentials immediately
      clears the latch.
    - Manual restart/reconnect after `AUTH_LATCH_RESTART_PROBE_COOLDOWN_SEC` (30 min) is allowed
      strictly 1 single-flight recovery probe (deleting the KV latch only if a fresh auth succeeds,
      or refreshing the latch timestamp for another 30 min if it still fails).
    """

    def __init__(self) -> None:
        self._loaded: bool = False
        self._latched_fp: Optional[str] = None
        self._latched_detail: str = ""
        self._latched_at: int = 0
        self._latched_updated_at: str = ""
        self._succeeded_fp: Optional[str] = None
        self._consecutive_failures: int = 0
        self._strike_fp: Optional[str] = None
        self._strike_service: Optional[str] = None
        self._retry_not_before_mono: float = 0.0
        self._pending_cooldown_probe: bool = False
        self._probe_in_flight: bool = False
        self.transient_retry_cooldown_sec: float = AUTH_TRANSIENT_RETRY_COOLDOWN_SEC
        self._lock: Optional[asyncio.Lock] = None
        self._lock_loop: Optional[asyncio.AbstractEventLoop] = None

    def _get_lock(self) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._lock is None or self._lock_loop is not loop:
            self._lock = asyncio.Lock()
            self._lock_loop = loop
        return self._lock

    def reset_for_tests(self) -> None:
        self._loaded = False
        self._latched_fp = None
        self._latched_detail = ""
        self._latched_at = 0
        self._latched_updated_at = ""
        self._succeeded_fp = None
        self._consecutive_failures = 0
        self._strike_fp = None
        self._strike_service = None
        self._retry_not_before_mono = 0.0
        self._pending_cooldown_probe = False
        self._probe_in_flight = False
        self.transient_retry_cooldown_sec = AUTH_TRANSIENT_RETRY_COOLDOWN_SEC
        self._lock = None
        self._lock_loop = None

    def is_latched_for(self, cfg: EmailConfig) -> bool:
        return bool(self._latched_fp and self._latched_fp == credential_fingerprint(cfg))

    def has_succeeded_for(self, cfg: EmailConfig) -> bool:
        return bool(self._succeeded_fp and self._succeeded_fp == credential_fingerprint(cfg))

    def is_cooldown_probe_pending(self) -> bool:
        return self._pending_cooldown_probe

    def has_pending_auth_strike(self, cfg: EmailConfig, *, service: Optional[str] = None) -> bool:
        fp = credential_fingerprint(cfg)
        if self._strike_fp != fp or self._consecutive_failures <= 0:
            return False
        if service is None:
            return True
        return self._strike_service in (None, service, "mail")

    def strike_cooldown_remaining(self, cfg: EmailConfig) -> float:
        fp = credential_fingerprint(cfg)
        if self._strike_fp != fp or self._consecutive_failures <= 0:
            return 0.0
        return max(0.0, self._retry_not_before_mono - time.monotonic())

    def format_status_message(self, detail: Optional[str] = None) -> str:
        raw = self._latched_detail if detail is None else detail
        clean = " ".join(str(raw or "").split()).strip()[:140]
        if clean:
            return (
                f"Authentication failed ({clean}). Polling paused to prevent account lockout. "
                "Edit connector and save to retry."
            )
        return AUTH_LATCH_STATUS_MSG

    def format_latched_error(self) -> str:
        if self._latched_detail:
            return f"{AUTH_LATCH_STATUS_MSG} Last error: {self._latched_detail}"
        return AUTH_LATCH_STATUS_MSG

    async def ensure_loaded(self, connector: YcpConnector, cfg: EmailConfig) -> None:
        async with self._get_lock():
            if self._loaded:
                return
            try:
                raw = await connector.kv_get(KV_AUTH_LATCH_KEY)
            except Exception:
                return
            self._loaded = True
            if not raw:
                return
            try:
                data = json.loads(raw)
            except Exception:
                return
            if isinstance(data, dict) and isinstance(data.get("fp"), str):
                saved_fp = data["fp"]
                saved_detail = str(data.get("detail") or "")
                saved_at = int(data.get("at") or 0) if isinstance(data.get("at"), (int, float)) else 0
                saved_updated_at = str(data.get("updatedAt") or "").strip()
                cur_fp = credential_fingerprint(cfg)
                cur_updated_at = _current_config_updated_at()
                if saved_fp != cur_fp or _should_unlock_by_updated_at(saved_updated_at, saved_at, cur_updated_at):
                    # Credentials changed OR user explicitly re-saved the connector -> clear stale latch!
                    self._latched_fp = None
                    self._latched_detail = ""
                    self._latched_at = 0
                    self._latched_updated_at = ""
                    self._pending_cooldown_probe = False
                    with contextlib.suppress(Exception):
                        await connector.kv_set(KV_AUTH_LATCH_KEY, None)
                    return

                # Same unchanged config: if >= 30 min elapsed since the latch tripped, permit strictly
                # ONE single-flight recovery probe on this fresh startup (KV stays persisted until fresh auth succeeds).
                if saved_at > 0 and (time.time() - saved_at) >= AUTH_LATCH_RESTART_PROBE_COOLDOWN_SEC:
                    self._latched_fp = None
                    self._latched_detail = saved_detail
                    self._latched_at = saved_at
                    self._latched_updated_at = saved_updated_at
                    self._pending_cooldown_probe = True
                    return

                self._latched_fp = saved_fp
                self._latched_detail = saved_detail
                self._latched_at = saved_at
                self._latched_updated_at = saved_updated_at
                self._pending_cooldown_probe = False

    async def check_or_raise(self, connector: YcpConnector, cfg: EmailConfig) -> None:
        await self.ensure_loaded(connector, cfg)
        if self.is_latched_for(cfg):
            raise EmailAuthBlockedError(self.format_latched_error(), retryable=False)

    async def acquire_auth_slot(
        self,
        connector: YcpConnector,
        cfg: EmailConfig,
        *,
        service: Optional[str] = None,
    ) -> bool:
        """Enforce persistent latch and single-flight gating for unverified, probe, or strike-1 attempts.

        Returns True when the caller holds the exclusive `_probe_in_flight` slot (must call
        `release_auth_slot()` in a `finally:` block), or False during healthy steady-state traffic.
        Raises `EmailAuthBlockedError` (0 mail-server calls) when blocked.
        """
        await self.ensure_loaded(connector, cfg)
        fp = credential_fingerprint(cfg)
        async with self._get_lock():
            if self._latched_fp == fp:
                raise EmailAuthBlockedError(self.format_latched_error(), retryable=False)

            has_any_strike = self._strike_fp == fp and self._consecutive_failures > 0
            if has_any_strike:
                # During an active strike-1 cooldown window, pause all services on this credential
                # so shared corporate AD accounts are never hammered.
                rem = self._retry_not_before_mono - time.monotonic()
                if rem > 0:
                    wait_s = max(1, int(rem + 0.999))
                    raise EmailAuthBlockedError(
                        f"Temporarily pausing mail authentication after a transient error; "
                        f"re-verifying in {wait_s}s to prevent account lockout.",
                        retryable=True,
                        retry_after_sec=wait_s,
                    )

            # Once cooldown elapses, only single-flight services matching the pending strike
            # so an unretried SMTP strike does not serialize concurrent IMAP reads indefinitely.
            strike_matches_service = has_any_strike and (
                service is None or service == "mail" or self._strike_service in (None, service, "mail")
            )
            needs_single_flight = (
                self._pending_cooldown_probe
                or self._succeeded_fp != fp
                or strike_matches_service
            )
            if not needs_single_flight:
                return False

            if self._probe_in_flight:
                raise EmailAuthBlockedError(
                    "Mail authentication verification is already in progress; pausing concurrent requests "
                    "to prevent account lockout.",
                    retryable=True,
                    retry_after_sec=10,
                )

            self._probe_in_flight = True
            return True

    def release_auth_slot(self) -> None:
        # Synchronous boolean clear is atomic on the single-threaded asyncio event loop and
        # cannot be interrupted by task cancellation while waiting on an I/O-holding lock.
        self._probe_in_flight = False

    @contextlib.asynccontextmanager
    async def auth_attempt(
        self,
        connector: YcpConnector,
        cfg: EmailConfig,
        *,
        service: Optional[str] = None,
    ):
        held_slot = await self.acquire_auth_slot(connector, cfg, service=service)
        try:
            yield held_slot
        finally:
            if held_slot:
                self.release_auth_slot()

    async def mark_auth_ok(
        self,
        connector: YcpConnector,
        cfg: EmailConfig,
        *,
        fresh_auth: bool = True,
        service: str = "mail",
    ) -> None:
        """Record live authentication success.

        - NEVER clears an already-active `_latched_fp` (prevents an in-flight keep-alive poll from
          erasing a latch tripped concurrently by MCP/outbox).
        - Only fresh authentication handshakes (`fresh_auth=True`) may clear `_pending_cooldown_probe`,
          mark `_succeeded_fp`, or reset `_consecutive_failures` (and only when no other service owns
          an active strike, preventing IMAP success from resetting an SMTP auth strike).
        """
        fp = credential_fingerprint(cfg)
        async with self._get_lock():
            self._loaded = True
            if self._latched_fp == fp:
                return
            if not fresh_auth:
                return
            self._succeeded_fp = fp
            if self._strike_fp != fp or self._strike_service in (None, service, "mail") or service == "mail":
                self._consecutive_failures = 0
                self._strike_fp = None
                self._strike_service = None
                self._retry_not_before_mono = 0.0
            if self._pending_cooldown_probe:
                self._pending_cooldown_probe = False
                self._latched_detail = ""
                self._latched_at = 0
                self._latched_updated_at = ""
                with contextlib.suppress(Exception):
                    await connector.kv_set(KV_AUTH_LATCH_KEY, None)

    def _apply_trip_state_locked(self, fp: str, safe_detail: str) -> Tuple[str, str]:
        now_sec = int(time.time())
        cur_updated_at = _current_config_updated_at()
        self._loaded = True
        self._latched_fp = fp
        self._latched_detail = safe_detail
        self._latched_at = now_sec
        self._latched_updated_at = cur_updated_at
        self._pending_cooldown_probe = False
        self._consecutive_failures = AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS
        self._strike_fp = fp
        self._retry_not_before_mono = 0.0
        payload_obj: Dict[str, Any] = {"v": 2, "fp": fp, "detail": safe_detail, "at": now_sec}
        if cur_updated_at:
            payload_obj["updatedAt"] = cur_updated_at
        return json.dumps(payload_obj, separators=(",", ":")), self.format_status_message(safe_detail)

    async def record_runtime_auth_failure(
        self,
        connector: YcpConnector,
        cfg: EmailConfig,
        detail: str,
        *,
        service: str = "mail",
        cooldown_sec: Optional[float] = None,
        strikes: int = 1,
    ) -> bool:
        """Atomically record a runtime auth error under a single lock acquisition.

        Returns True if the persistent latch is now tripped (caller must pause), or False if this is
        the first transient failure on a previously authenticated session (caller should close the
        connection, report degraded, wait out cooldown, and re-verify once on a fresh connection).
        """
        fp = credential_fingerprint(cfg)
        safe_detail = redact_secret(str(detail or ""), cfg.password)[:240]
        cd = self.transient_retry_cooldown_sec if cooldown_sec is None else max(0.05, float(cooldown_sec))
        delta = max(1, int(strikes))
        status_msg: Optional[str] = None
        async with self._get_lock():
            if self._latched_fp == fp:
                return True
            if self._succeeded_fp == fp and not self._pending_cooldown_probe:
                if self._strike_fp != fp:
                    self._strike_fp = fp
                    self._strike_service = service
                    self._consecutive_failures = 0
                elif self._strike_service is None:
                    self._strike_service = service
                self._consecutive_failures += delta
                if self._consecutive_failures < AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS:
                    self._retry_not_before_mono = time.monotonic() + cd
                    return False
            payload, status_msg = self._apply_trip_state_locked(fp, safe_detail)
            with contextlib.suppress(Exception):
                await connector.kv_set(KV_AUTH_LATCH_KEY, payload)
        if status_msg is not None:
            with contextlib.suppress(Exception):
                await connector.report_status("error", status_msg)
        return True

    async def try_cooldown_unlatch_on_reconnect(self, connector: YcpConnector, cfg: EmailConfig) -> bool:
        """Allow a single recovery probe on manual WebSocket reconnect once cooldown has elapsed."""
        await self.ensure_loaded(connector, cfg)
        fp = credential_fingerprint(cfg)
        re_report: Optional[str] = None
        async with self._get_lock():
            if self._latched_fp != fp:
                return False
            if self._latched_at > 0 and (time.time() - self._latched_at) >= AUTH_LATCH_RESTART_PROBE_COOLDOWN_SEC:
                self._latched_fp = None
                self._pending_cooldown_probe = True
                self._consecutive_failures = 0
                self._strike_fp = None
                self._strike_service = None
                self._retry_not_before_mono = 0.0
                return True
            re_report = self.format_status_message()
        if re_report is not None:
            with contextlib.suppress(Exception):
                await connector.report_status("error", re_report)
        return False

    async def trip(self, connector: YcpConnector, cfg: EmailConfig, detail: str) -> None:
        safe_detail = redact_secret(str(detail or ""), cfg.password)[:240]
        fp = credential_fingerprint(cfg)
        async with self._get_lock():
            payload, status_msg = self._apply_trip_state_locked(fp, safe_detail)
            with contextlib.suppress(Exception):
                await connector.kv_set(KV_AUTH_LATCH_KEY, payload)
        with contextlib.suppress(Exception):
            await connector.report_status("error", status_msg)


auth_latch = AuthLatch()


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
    # Newer html.parser (3.14, late 3.13.x) parses <title> as RCDATA, so a malformed unclosed <title>
    # would swallow the whole body as title text. Keep tokenizing tags inside <title>; its text is
    # skipped anyway and <body> implicitly closes it.
    RCDATA_CONTENT_ELEMENTS = ("textarea",)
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


class WatchRulesStore:
    """Persistent runtime watch-folder rules (`email_watch_rules_v1`) configurable by AI or config."""

    def __init__(self) -> None:
        self._loaded: bool = False
        self._override: bool = False
        self._folders: List[str] = []
        self._include_subfolders: bool = False
        self._exclude_folders: List[str] = []
        self._updated_at: Optional[int] = None
        self._version: int = 0
        self._lock = asyncio.Lock()
        self._mutation_lock = asyncio.Lock()

    @property
    def version(self) -> int:
        return self._version

    def reset_for_tests(self) -> None:
        self._loaded = False
        self._override = False
        self._folders = []
        self._include_subfolders = False
        self._exclude_folders = []
        self._updated_at = None
        self._version += 1

    def load_from_json(self, raw: Optional[str]) -> None:
        self._override = False
        self._folders = []
        self._include_subfolders = False
        self._exclude_folders = []
        self._updated_at = None
        if not raw:
            self._loaded = True
            return
        try:
            data = json.loads(raw)
        except Exception:
            self._loaded = True
            return
        if not isinstance(data, dict) or not data.get("override"):
            self._loaded = True
            return
        try:
            folders = parse_folder_list(data.get("folders"), field_name="folders", allow_empty=True, default=())
            excludes = parse_folder_list(data.get("excludeFolders"), field_name="excludeFolders", allow_empty=True, default=())
        except ValueError:
            self._loaded = True
            return
        if not folders:
            self._loaded = True
            return
        self._override = True
        self._folders = folders
        self._include_subfolders = bool(data.get("includeSubfolders", False))
        self._exclude_folders = excludes
        raw_ts = data.get("updatedAt")
        self._updated_at = int(raw_ts) if isinstance(raw_ts, (int, float)) and not isinstance(raw_ts, bool) else None
        self._loaded = True

    async def ensure_loaded(self, connector: YcpConnector) -> None:
        async with self._lock:
            if self._loaded:
                return
            raw = await connector.kv_get(KV_WATCH_RULES_KEY)
            self.load_from_json(raw)

    def current_rule(self, cfg: EmailConfig) -> Dict[str, Any]:
        if self._override and self._folders:
            return {
                "source": "runtime_rule",
                "folders": list(self._folders),
                "includeSubfolders": bool(self._include_subfolders),
                "excludeFolders": list(self._exclude_folders),
                "updatedAt": self._updated_at,
            }
        return {
            "source": "config",
            "folders": list(cfg.folders or [cfg.folder]),
            "includeSubfolders": bool(cfg.include_subfolders),
            "excludeFolders": [],
            "updatedAt": None,
        }

    async def set_rule(
        self,
        connector: YcpConnector,
        *,
        folders: Sequence[str],
        include_subfolders: bool,
        exclude_folders: Sequence[str],
    ) -> Dict[str, Any]:
        clean_folders = parse_folder_list(list(folders), field_name="folders", allow_empty=False)
        clean_excludes = parse_folder_list(list(exclude_folders), field_name="excludeFolders", allow_empty=True, default=())
        if len(clean_excludes) > MAX_EXCLUDED_FOLDERS:
            raise ValueError(
                f"exclude_folders cannot exceed {MAX_EXCLUDED_FOLDERS} entries (got {len(clean_excludes)})"
            )
        now_ts = int(time.time())
        payload = json.dumps(
            {
                "v": 1,
                "override": True,
                "folders": clean_folders,
                "includeSubfolders": bool(include_subfolders),
                "excludeFolders": clean_excludes,
                "updatedAt": now_ts,
            },
            ensure_ascii=False,
            separators=(",", ":"),
        )
        if len(payload.encode("utf-8")) > MAX_KV_STATE_BYTES:
            raise ValueError(
                f"Watch folder rules payload exceeds maximum storage size ({MAX_KV_STATE_BYTES} bytes)"
            )
        async with self._lock:
            await connector.kv_set(KV_WATCH_RULES_KEY, payload)
            self._loaded = True
            self._override = True
            self._folders = clean_folders
            self._include_subfolders = bool(include_subfolders)
            self._exclude_folders = clean_excludes
            self._updated_at = now_ts
            self._version += 1
        return {
            "source": "runtime_rule",
            "folders": list(clean_folders),
            "includeSubfolders": bool(include_subfolders),
            "excludeFolders": list(clean_excludes),
            "updatedAt": now_ts,
        }

    async def clear_rule(self, connector: YcpConnector, cfg: EmailConfig) -> Dict[str, Any]:
        async with self._lock:
            await connector.kv_set(KV_WATCH_RULES_KEY, None)
            self._loaded = True
            self._override = False
            self._folders = []
            self._include_subfolders = False
            self._exclude_folders = []
            self._updated_at = None
            self._version += 1
        return self.current_rule(cfg)


watch_rules_store = WatchRulesStore()


class EmailStateStore:
    """In-memory + YCP KV state holding per-folder IMAP UID / EWS watermarks, sent Message-ID LRU, and threads."""

    def __init__(self, *, max_bytes: int = MAX_KV_STATE_BYTES) -> None:
        self.max_bytes = max_bytes
        self.folder: str = ""
        self.uidvalidity: Optional[str] = None
        self.last_uid: int = 0
        self.ews_folder: str = ""
        self.ews_watermark_dt: Optional[str] = None
        self._imap_cursors: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self._ews_cursors: "OrderedDict[str, str]" = OrderedDict()
        self._ews_seen_ids: "OrderedDict[str, None]" = OrderedDict()
        self._sent_ids: "OrderedDict[str, None]" = OrderedDict()
        self._threads: "OrderedDict[str, Dict[str, Any]]" = OrderedDict()
        self._loaded: bool = False
        self._lock = asyncio.Lock()

    def reset_for_tests(self) -> None:
        self.folder = ""
        self.uidvalidity = None
        self.last_uid = 0
        self.ews_folder = ""
        self.ews_watermark_dt = None
        self._imap_cursors.clear()
        self._ews_cursors.clear()
        self._ews_seen_ids.clear()
        self._sent_ids.clear()
        self._threads.clear()
        self._loaded = False
        auth_latch.reset_for_tests()
        endpoint_manager.reset_for_tests()
        watch_rules_store.reset_for_tests()

    def load_from_json(self, raw: Optional[str]) -> None:
        self.folder = ""
        self.uidvalidity = None
        self.last_uid = 0
        self.ews_folder = ""
        self.ews_watermark_dt = None
        self._imap_cursors.clear()
        self._ews_cursors.clear()
        self._ews_seen_ids.clear()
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

        raw_imap_cursors = data.get("imap_cursors")
        if isinstance(raw_imap_cursors, dict):
            for fname, cval in raw_imap_cursors.items():
                if isinstance(fname, str) and fname.strip() and isinstance(cval, dict):
                    cuv = cval.get("uidvalidity")
                    if cuv is None or not str(cuv):
                        continue
                    try:
                        clast = max(0, int(cval.get("last_uid") or 0))
                    except (TypeError, ValueError):
                        clast = 0
                    key = _folder_cursor_key(fname)
                    self._imap_cursors[key] = {"uidvalidity": str(cuv), "last_uid": clast}
            while len(self._imap_cursors) > MAX_FOLDER_CURSORS:
                self._imap_cursors.popitem(last=False)
        if self.folder and self.uidvalidity is not None:
            pkey = _folder_cursor_key(self.folder)
            if pkey not in self._imap_cursors:
                self._imap_cursors[pkey] = {"uidvalidity": self.uidvalidity, "last_uid": self.last_uid}

        if isinstance(data.get("ews_folder"), str):
            self.ews_folder = data["ews_folder"]
        raw_wm = data.get("ews_watermark_dt")
        if isinstance(raw_wm, str) and raw_wm.strip():
            self.ews_watermark_dt = raw_wm.strip()

        raw_ews_cursors = data.get("ews_cursors")
        if isinstance(raw_ews_cursors, dict):
            for fname, wm in raw_ews_cursors.items():
                if isinstance(fname, str) and fname.strip() and isinstance(wm, str) and wm.strip():
                    self._ews_cursors[_ews_cursor_key(fname)] = wm.strip()
            while len(self._ews_cursors) > MAX_FOLDER_CURSORS:
                self._ews_cursors.popitem(last=False)
        if self.ews_folder and self.ews_watermark_dt:
            ekey = _ews_cursor_key(self.ews_folder)
            if ekey not in self._ews_cursors:
                self._ews_cursors[ekey] = self.ews_watermark_dt

        raw_ews_seen = data.get("ews_seen_ids")
        if isinstance(raw_ews_seen, list):
            for item in raw_ews_seen[-MAX_EWS_SEEN_IDS:]:
                if isinstance(item, str) and item.strip():
                    self._ews_seen_ids[item.strip()] = None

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

    def get_imap_cursor(self, folder: str) -> Tuple[Optional[str], int]:
        key = _folder_cursor_key(folder)
        entry = self._imap_cursors.get(key)
        if entry is not None:
            return str(entry["uidvalidity"]), max(0, int(entry.get("last_uid") or 0))
        if self.uidvalidity is not None and _folder_cursor_key(self.folder) == key:
            return self.uidvalidity, self.last_uid
        return None, 0

    def set_imap_cursor(self, folder: str, uidvalidity: str, last_uid: int, *, is_primary: bool = False) -> None:
        key = _folder_cursor_key(folder)
        clean_uv = str(uidvalidity)
        clean_uid = max(0, int(last_uid))
        if key in self._imap_cursors:
            self._imap_cursors.move_to_end(key)
        self._imap_cursors[key] = {"uidvalidity": clean_uv, "last_uid": clean_uid}
        while len(self._imap_cursors) > MAX_FOLDER_CURSORS:
            self._imap_cursors.popitem(last=False)
        if is_primary:
            self.folder = folder
            self.uidvalidity = clean_uv
            self.last_uid = clean_uid

    def get_ews_cursor(self, folder: str) -> Optional[str]:
        key = _ews_cursor_key(folder)
        wm = self._ews_cursors.get(key)
        if wm:
            return wm
        if self.ews_watermark_dt and _ews_cursor_key(self.ews_folder) == key:
            return self.ews_watermark_dt
        return None

    def set_ews_cursor(self, folder: str, watermark_iso: str, *, is_primary: bool = False) -> None:
        key = _ews_cursor_key(folder)
        clean_wm = str(watermark_iso).strip()
        if not clean_wm:
            return
        if key in self._ews_cursors:
            self._ews_cursors.move_to_end(key)
        self._ews_cursors[key] = clean_wm
        while len(self._ews_cursors) > MAX_FOLDER_CURSORS:
            self._ews_cursors.popitem(last=False)
        if is_primary:
            self.ews_folder = folder
            self.ews_watermark_dt = clean_wm

    def serialize(self) -> str:
        """Serialize state to compact JSON strictly bounded under `self.max_bytes` (< 32 KiB)."""
        while len(self._imap_cursors) > MAX_FOLDER_CURSORS:
            self._imap_cursors.popitem(last=False)
        while len(self._ews_cursors) > MAX_FOLDER_CURSORS:
            self._ews_cursors.popitem(last=False)
        while len(self._sent_ids) > MAX_SENT_IDS:
            self._sent_ids.popitem(last=False)
        while len(self._ews_seen_ids) > MAX_EWS_SEEN_IDS:
            self._ews_seen_ids.popitem(last=False)
        while len(self._threads) > MAX_THREAD_ENTRIES:
            self._threads.popitem(last=False)

        def _dump() -> str:
            payload: Dict[str, Any] = {
                "v": 1,
                "folder": self.folder,
                "uidvalidity": self.uidvalidity,
                "last_uid": self.last_uid,
                "sent_ids": list(self._sent_ids.keys()),
                "threads": dict(self._threads),
            }
            if self._imap_cursors:
                payload["imap_cursors"] = dict(self._imap_cursors)
            if self.ews_folder or self.ews_watermark_dt or self._ews_seen_ids or self._ews_cursors:
                payload["ews_folder"] = self.ews_folder
                payload["ews_watermark_dt"] = self.ews_watermark_dt
                payload["ews_seen_ids"] = list(self._ews_seen_ids.keys())
                if self._ews_cursors:
                    payload["ews_cursors"] = dict(self._ews_cursors)
            return json.dumps(payload, ensure_ascii=False, separators=(",", ":"))

        encoded = _dump()
        while len(encoded.encode("utf-8")) > self.max_bytes:
            if len(self._ews_seen_ids) > 32:
                self._ews_seen_ids.popitem(last=False)
            elif self._threads:
                self._threads.popitem(last=False)
            elif self._ews_seen_ids:
                self._ews_seen_ids.popitem(last=False)
            elif self._sent_ids:
                self._sent_ids.popitem(last=False)
            elif len(self._imap_cursors) > 1:
                self._imap_cursors.popitem(last=False)
            elif len(self._ews_cursors) > 1:
                self._ews_cursors.popitem(last=False)
            else:
                break
            encoded = _dump()
        return encoded

    @staticmethod
    def _ews_seen_digest(item_id: str) -> str:
        return hashlib.sha256(item_id.strip().encode("utf-8")).hexdigest()[:24]

    def has_ews_seen(self, item_id: str) -> bool:
        clean = str(item_id or "").strip()
        if not clean:
            return False
        return (self._ews_seen_digest(clean) in self._ews_seen_ids) or (clean in self._ews_seen_ids)

    def record_ews_seen(self, item_id: str) -> None:
        clean = str(item_id or "").strip()
        if not clean:
            return
        key = self._ews_seen_digest(clean)
        if key in self._ews_seen_ids:
            self._ews_seen_ids.move_to_end(key)
        else:
            self._ews_seen_ids[key] = None
        while len(self._ews_seen_ids) > MAX_EWS_SEEN_IDS:
            self._ews_seen_ids.popitem(last=False)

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
        ews_item_id: Optional[str] = None,
        conversation_id: str = "",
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

        existing_folder = str(entry.get("folder") or "").strip()
        folder_changed = (
            bool(folder)
            and bool(existing_folder)
            and _folder_cursor_key(folder).lower() != _folder_cursor_key(existing_folder).lower()
        )
        # Preserve existing inbound folder on outbound bot replies (which carry neither uid nor ews_item_id).
        if folder and (not existing_folder or uid is not None or ews_item_id is not None):
            entry["folder"] = folder[:128]
        if conversation_id:
            entry["conversationId"] = conversation_id[:256]

        # IMAP UIDs are strictly folder-scoped (RFC 3501): reset cached UIDs if a thread moves across IMAP folders.
        if uid is not None and uid > 0 and folder_changed:
            uids = [int(uid)]
        else:
            uids = [int(u) for u in (entry.get("uids") or []) if isinstance(u, int) and u > 0]
            if uid is not None and uid > 0 and uid not in uids:
                uids.append(uid)
                uids = sorted(uids)[-MAX_UIDS_PER_THREAD:]
        if uids:
            entry["uids"] = uids

        ews_ids = [str(i) for i in (entry.get("ewsItemIds") or []) if isinstance(i, str) and i.strip()]
        if ews_item_id and ews_item_id.strip():
            clean_eid = ews_item_id.strip()[:512]
            if clean_eid in ews_ids:
                ews_ids.remove(clean_eid)
            ews_ids.append(clean_eid)
            ews_ids = ews_ids[-MAX_EWS_ITEMS_PER_THREAD:]
        if ews_ids:
            entry["ewsItemIds"] = ews_ids

        entry["updatedAt"] = int(time.time())
        if thread_id in self._threads:
            self._threads.move_to_end(thread_id)
        self._threads[thread_id] = entry
        while len(self._threads) > MAX_THREAD_ENTRIES:
            self._threads.popitem(last=False)

    def clear_cached_uids(self, folder: Optional[str] = None) -> None:
        """Drop cached folder-specific UID lists after UIDVALIDITY or folder changes."""
        target_key = _folder_cursor_key(folder).lower() if folder else None
        for entry in self._threads.values():
            if target_key is None:
                entry.pop("uids", None)
            else:
                ef = str(entry.get("folder") or "")
                if not ef or _folder_cursor_key(ef).lower() == target_key:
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


# Python 3.14+ imaplib does its own sock.recv() buffering in `_readbuf` (already safe across socket
# timeouts) and turned `IMAP4.file` into a read-only, warning-emitting property, so the unbuffered
# `file` swap below only applies to older interpreters.
_IMAPLIB_OWN_BUFFERING = isinstance(getattr(imaplib.IMAP4, "file", None), property)


def _imaplib_buffers_reads(imap: Any) -> bool:
    return _IMAPLIB_OWN_BUFFERING and isinstance(imap, imaplib.IMAP4)


def _imap_has_buffered_bytes(imap: Any) -> bool:
    """True when imaplib already holds unread bytes that select() on the socket cannot see."""
    return _imaplib_buffers_reads(imap) and any(getattr(imap, "_readbuf", None) or ())


class _UnbufferedImapReadMixin:
    """Guarantee exact-size literal reads on unbuffered RawIOBase (SocketIO) streams."""

    def read(self, size: int) -> bytes:
        if size <= 0:
            return b""
        if _IMAPLIB_OWN_BUFFERING:
            data = super().read(size)  # type: ignore[misc]
            if len(data) < size:
                raise self.abort(  # type: ignore[attr-defined]
                    f"unexpected EOF while reading literal ({len(data)}/{size} bytes)"
                )
            return data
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
        if _IMAPLIB_OWN_BUFFERING:
            return super().open(host, port, timeout)
        self.host = host
        self.port = port
        self.sock = self._create_socket(timeout)
        self.file = self.sock.makefile("rb", buffering=0)

    def starttls(self, ssl_context: Optional[ssl.SSLContext] = None) -> Tuple[str, List[Any]]:
        res = super().starttls(ssl_context=ssl_context)
        if _IMAPLIB_OWN_BUFFERING:
            return res
        old_file = self.file
        self.file = self.sock.makefile("rb", buffering=0)
        with contextlib.suppress(Exception):
            old_file.close()
        return res


class _UnbufferedIMAP4_SSL(_UnbufferedImapReadMixin, imaplib.IMAP4_SSL):
    """IMAP4_SSL client with unbuffered socket file so select() + SSL.pending() never desync during IDLE."""

    def open(self, host: str = "", port: int = imaplib.IMAP4_SSL_PORT, timeout: Optional[float] = None) -> None:
        if _IMAPLIB_OWN_BUFFERING:
            return super().open(host, port, timeout)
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


def send_imap_id(imap: imaplib.IMAP4) -> None:
    """Send RFC 2971 IMAP ID command (required by NetEase 163/126/yeah.net) without mutating imaplib globals."""
    tag = imap._new_tag()
    if isinstance(tag, str):
        tag = tag.encode("ascii")
    imap.send(tag + b' ID ("name" "YiConsole" "version" "1.1" "vendor" "YiConsole")\r\n')
    try:
        for _ in range(64):
            line = imap.readline()
            if not line:
                raise imaplib.IMAP4.abort("IMAP server closed connection during ID command")
            if line.startswith(tag + b" "):
                return
        raise imaplib.IMAP4.abort("IMAP ID response exceeded 64 untagged lines")
    finally:
        imap.tagged_commands.pop(tag, None)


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
        try:
            typ, _dat = imap.login(cfg.username, cfg.password)
        except imaplib.IMAP4.abort:
            raise
        except imaplib.IMAP4.error as login_exc:
            raise EmailAuthError(_format_exc_redacted(login_exc, cfg.password)) from None
        if typ != "OK":
            raise EmailAuthError("IMAP login failed")

        caps = {
            c.decode("ascii", errors="ignore").upper() if isinstance(c, bytes) else str(c).upper()
            for c in (getattr(imap, "capabilities", ()) or ())
        }
        if cfg.needs_imap_id or needs_netease_imap_id(cfg.imap_host) or "ID" in caps:
            _clamp_socket_timeout(imap, phase_deadline)
            send_imap_id(imap)
        return imap
    except EmailAuthError:
        force_close_imap(imap)
        raise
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
    wake_event: Optional[threading.Event] = None,
    renew_sec: float = IMAP_IDLE_RENEW_SEC,
) -> bool:
    """Enter RFC 2177 IDLE on the dedicated poller connection until new mail, wake, renew timeout, or stop.

    Returns True if server signaled new mail (EXISTS/RECENT), False on wake, renew timeout, or stop.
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
        # Probe 1 byte non-blockingly on unbuffered sockets before calling blocking readline()
        # so TLS 1.3 post-handshake frames (e.g. NewSessionTicket) continue the select loop
        # cleanly instead of stalling 20s and tearing down IDLE.
        can_nonblock_probe = (
            (_imaplib_buffers_reads(imap) or isinstance(getattr(imap, "file", None), io.RawIOBase))
            and callable(getattr(sock, "recv", None))
            and callable(getattr(sock, "setblocking", None))
        )
        deadline = time.monotonic() + max(1.0, float(renew_sec))
        while (
            not stop_event.is_set()
            and not (wake_event is not None and wake_event.is_set())
            and not saw_activity
        ):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            pending_fn = getattr(sock, "pending", None)
            buffered = _imap_has_buffered_bytes(imap)
            has_pending = buffered or bool(pending_fn and pending_fn() > 0)
            if not has_pending:
                wait_slice = min(0.2, remaining)
                readable, _, _ = select.select([sock], [], [], wait_slice)
                if not readable:
                    continue
            first_byte = b""
            # Probing the raw socket would skip bytes imaplib already buffered, so read them in order first
            if can_nonblock_probe and not buffered:
                try:
                    sock.setblocking(False)
                    first_byte = sock.recv(1)
                except ssl.SSLWantWriteError:
                    with contextlib.suppress(Exception):
                        select.select([], [sock], [], min(0.05, max(0.01, remaining)))
                    continue
                except (ssl.SSLWantReadError, BlockingIOError):
                    continue
                finally:
                    with contextlib.suppress(Exception):
                        sock.settimeout(DEFAULT_IO_TIMEOUT_SEC)
                if not first_byte:
                    raise ConnectionError("IMAP IDLE connection closed by server")
            if first_byte == b"\n":
                line = first_byte
            else:
                try:
                    rest = imap.readline()
                except ssl.SSLWantWriteError:
                    if first_byte:
                        raise
                    with contextlib.suppress(Exception):
                        select.select([], [sock], [], min(0.05, max(0.01, remaining)))
                    continue
                except (ssl.SSLWantReadError, BlockingIOError):
                    if first_byte:
                        raise
                    continue
                if not rest:
                    raise ConnectionError("IMAP IDLE connection closed by server")
                line = first_byte + rest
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


async def _wait_stop_or_wake(
    async_stop: Optional[asyncio.Event],
    async_wake: Optional[asyncio.Event],
    stop_event: threading.Event,
    timeout_sec: float,
) -> str:
    """Wait up to `timeout_sec` for either stop or watch-rule wake signal. Returns 'stop', 'wake', or 'timeout'."""
    if stop_event.is_set() or (async_stop is not None and async_stop.is_set()):
        return "stop"
    if async_wake is not None and async_wake.is_set():
        return "wake"
    if async_stop is None and async_wake is None:
        stopped = await asyncio.to_thread(stop_event.wait, timeout_sec)
        return "stop" if stopped else "timeout"

    waiters: List[asyncio.Task[Any]] = []
    if async_stop is not None:
        waiters.append(asyncio.create_task(async_stop.wait()))
    if async_wake is not None:
        waiters.append(asyncio.create_task(async_wake.wait()))
    try:
        done, pending = await asyncio.wait(waiters, timeout=max(0.01, float(timeout_sec)), return_when=asyncio.FIRST_COMPLETED)
        for p in pending:
            p.cancel()
        if pending:
            await asyncio.gather(*pending, return_exceptions=True)
        if not done:
            return "timeout"
        if stop_event.is_set() or (async_stop is not None and async_stop.is_set()):
            return "stop"
        return "wake"
    except asyncio.CancelledError:
        for w in waiters:
            w.cancel()
        await asyncio.gather(*waiters, return_exceptions=True)
        raise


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
        auth_retry_cooldown_sec: float = AUTH_TRANSIENT_RETRY_COOLDOWN_SEC,
    ) -> None:
        self._conn = connector
        self._store = store
        self._idle_renew_sec = idle_renew_sec
        self._poll_interval_override_sec = poll_interval_override_sec
        self._auth_retry_cooldown_sec = max(0.05, float(auth_retry_cooldown_sec))
        self._stop_event = threading.Event()
        self._wake_event = threading.Event()
        self._async_stop: Optional[asyncio.Event] = None
        self._async_wake: Optional[asyncio.Event] = None
        self._task: Optional[asyncio.Task[None]] = None
        self._imap: Optional[imaplib.IMAP4] = None
        self._idle_disabled_for_server = False
        self._catalog_cache: Optional[List[Dict[str, Any]]] = None
        self._catalog_ts: float = 0.0
        self._catalog_rules_version: int = -1
        self._last_effective_folders: List[str] = []

    def stop(self) -> None:
        self._stop_event.set()
        self._wake_event.set()
        if self._async_stop is not None:
            self._async_stop.set()
        if self._async_wake is not None:
            self._async_wake.set()

    def notify_watch_rules_changed(self) -> None:
        self._catalog_rules_version = -1
        self._wake_event.set()
        if self._async_wake is not None:
            self._async_wake.set()

    def start(self) -> asyncio.Task[None]:
        if self._task is not None and not self._task.done():
            return self._task
        self._stop_event.clear()
        self._wake_event.clear()
        self._async_stop = asyncio.Event()
        self._async_wake = asyncio.Event()
        self._task = asyncio.create_task(self.run_loop())
        return self._task

    def _list_folders_on_connection(self, imap: imaplib.IMAP4) -> List[Dict[str, Any]]:
        typ, data = imap.list()
        if typ != "OK":
            raise imaplib.IMAP4.error(f"IMAP LIST failed: {typ}")
        folders: List[Dict[str, Any]] = []
        for item in data or ():
            parsed = parse_imap_list_item(item)
            if parsed is not None:
                folders.append(parsed)
        return folders

    async def _resolve_effective_folders(self, imap: imaplib.IMAP4, cfg: EmailConfig) -> List[str]:
        await watch_rules_store.ensure_loaded(self._conn)
        rule = watch_rules_store.current_rule(cfg)
        need_catalog = bool(rule["includeSubfolders"] or rule["excludeFolders"])
        catalog: Optional[List[Dict[str, Any]]] = None
        if need_catalog:
            now = time.monotonic()
            if (
                self._catalog_cache is None
                or self._catalog_rules_version != watch_rules_store.version
                or (now - self._catalog_ts) >= FOLDER_CATALOG_TTL_SEC
            ):
                self._catalog_cache = await asyncio.to_thread(self._list_folders_on_connection, imap)
                self._catalog_ts = now
                self._catalog_rules_version = watch_rules_store.version
            catalog = self._catalog_cache

        effective, truncated = expand_watch_folders(
            rule["folders"],
            include_subfolders=bool(rule["includeSubfolders"]),
            exclude_folders=rule["excludeFolders"],
            catalog=catalog,
            protocol="imap",
            max_folders=MAX_WATCHED_FOLDERS,
        )
        if truncated:
            sys.stderr.write(
                f"[email] warning: IMAP watched folder list exceeded {MAX_WATCHED_FOLDERS}; capped at {len(effective)} folder(s)\n"
            )
            sys.stderr.flush()
        if not effective:
            effective = [cfg.folder]
        self._last_effective_folders = list(effective)
        return effective

    def _sync_fetch_blocking(
        self,
        imap: imaplib.IMAP4,
        folder: str,
        mark_seen: bool,
        saved_uv: Optional[str],
        saved_last_uid: int,
    ) -> Dict[str, Any]:
        """Run on poller thread using the poller's private IMAP connection."""
        uv = imap_select_folder(imap, folder, readonly=not mark_seen)

        # First startup, newly added folder, or UIDVALIDITY reset: record baseline without flooding historical mail.
        if saved_uv is None or saved_uv != uv:
            typ, data = imap.uid("SEARCH", None, "ALL")
            all_uids = imap_parse_uid_list(data) if typ == "OK" else []
            highest = max(all_uids) if all_uids else 0
            return {
                "baseline_reset": True,
                "uidvalidity_changed": saved_uv is not None and saved_uv != uv,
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
        # Process up to 50 emails per cycle per folder so cursors advance promptly and stay responsive.
        for uid in new_uids[:50]:
            raw = imap_fetch_raw_peek(imap, uid)
            if raw is not None:
                fetched.append((uid, raw))
        return {
            "baseline_reset": False,
            "uidvalidity_changed": False,
            "uidvalidity": uv,
            "highest_uid": max(new_uids) if new_uids else saved_last_uid,
            "has_more": len(new_uids) > 50,
            "messages": fetched,
        }

    async def sync_once_with_connection(self, imap: imaplib.IMAP4, cfg: EmailConfig) -> bool:
        """Perform one incremental sync cycle across all effective watched folders.

        Returns True if more new emails remain to be fetched immediately.
        """
        await self._store.ensure_loaded(self._conn)
        effective_folders = await self._resolve_effective_folders(imap, cfg)

        any_has_more = False
        first_folder_err: Optional[Exception] = None
        succeeded_count = 0

        for idx, folder in enumerate(effective_folders):
            is_primary = idx == 0
            saved_uv, saved_last_uid = self._store.get_imap_cursor(folder)
            try:
                res = await asyncio.to_thread(
                    self._sync_fetch_blocking,
                    imap,
                    folder,
                    cfg.mark_seen,
                    saved_uv,
                    saved_last_uid,
                )
            except imaplib.IMAP4.abort:
                raise
            except EmailAuthError:
                raise
            except imaplib.IMAP4.error as folder_exc:
                if len(effective_folders) == 1:
                    raise
                if first_folder_err is None:
                    first_folder_err = folder_exc
                sys.stderr.write(
                    f"[email] warning: skipping watched IMAP folder {folder!r}: {_format_exc_redacted(folder_exc, cfg.password)}\n"
                )
                sys.stderr.flush()
                continue

            succeeded_count += 1
            uv = str(res["uidvalidity"])
            if res["baseline_reset"]:
                if res.get("uidvalidity_changed"):
                    self._store.clear_cached_uids(folder=folder)
                self._store.set_imap_cursor(folder, uv, int(res["highest_uid"]), is_primary=is_primary)
                await self._store.save(self._conn)
                continue

            messages: List[Tuple[int, bytes]] = res["messages"]
            cur_last_uid = saved_last_uid
            dirty = False

            try:
                for uid, raw_bytes in messages:
                    parsed = parse_email_message(
                        raw_bytes,
                        uid=uid,
                        uidvalidity=uv,
                        folder=folder,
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
                            folder=folder,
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
                                "folder": folder,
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

                    if uid > cur_last_uid:
                        cur_last_uid = uid
                        dirty = True
            finally:
                if dirty:
                    self._store.set_imap_cursor(folder, uv, cur_last_uid, is_primary=is_primary)
                    await self._store.save(self._conn)
            if res.get("has_more"):
                any_has_more = True

        if succeeded_count == 0 and first_folder_err is not None:
            raise first_folder_err
        return any_has_more

    async def sync_once_isolated(self, cfg: EmailConfig) -> None:
        """Convenience helper for tests and single-shot sync using an isolated IMAP connection."""
        imap = await asyncio.to_thread(open_imap_connection, cfg, timeout=DEFAULT_IO_TIMEOUT_SEC, unbuffered=True)
        try:
            await self.sync_once_with_connection(imap, cfg)
        finally:
            await asyncio.to_thread(close_imap_quietly, imap)

    async def run_loop(
        self,
        *,
        cfg_override: Optional[EmailConfig] = None,
        latch_cfg: Optional[EmailConfig] = None,
        max_consecutive_net_errors: Optional[int] = None,
    ) -> str:
        _active_pollers.add(self)
        try:
            return await self._run_loop_inner(
                cfg_override=cfg_override,
                latch_cfg=latch_cfg,
                max_consecutive_net_errors=max_consecutive_net_errors,
            )
        finally:
            _active_pollers.discard(self)

    async def _run_loop_inner(
        self,
        *,
        cfg_override: Optional[EmailConfig] = None,
        latch_cfg: Optional[EmailConfig] = None,
        max_consecutive_net_errors: Optional[int] = None,
    ) -> str:
        """Run the IMAP IDLE/polling loop.

        Returns 'stopped', 'auth_latched', or 'rediscover' (when consecutive network errors hit threshold).
        """
        if cfg_override is not None:
            cfg = cfg_override
        else:
            try:
                cfg = load_active_config()
            except ValueError as exc:
                await self._conn.report_status("degraded", f"Email connector configuration incomplete: {exc}")
                return "stopped"
        auth_cfg = latch_cfg or cfg
        if self._async_wake is None:
            self._async_wake = asyncio.Event()

        await auth_latch.ensure_loaded(self._conn, auth_cfg)
        if auth_latch.is_latched_for(auth_cfg):
            with contextlib.suppress(Exception):
                await self._conn.report_status("error", auth_latch.format_status_message())
            await self._wait_until_stopped()
            return "auth_latched"

        backoff = 2.0
        consecutive_net_errors = 0
        while not self._stop_event.is_set():
            if auth_latch.is_latched_for(auth_cfg):
                await self._wait_until_stopped()
                return "auth_latched"
            if auth_latch.has_pending_auth_strike(auth_cfg, service="imap"):
                rem = auth_latch.strike_cooldown_remaining(auth_cfg)
                if rem > 0:
                    if await self._wait_sleep(rem):
                        break
                    continue
            imap: Optional[imaplib.IMAP4] = None
            try:
                async with auth_latch.auth_attempt(self._conn, auth_cfg, service="imap"):
                    try:
                        imap = await asyncio.to_thread(
                            open_imap_connection, cfg, timeout=DEFAULT_IO_TIMEOUT_SEC, unbuffered=True
                        )
                    except EmailAuthError as auth_exc:
                        if isinstance(auth_exc, EmailAuthBlockedError):
                            raise
                        safe_err = _format_exc_redacted(auth_exc, cfg.password)
                        await auth_latch.record_runtime_auth_failure(
                            self._conn,
                            auth_cfg,
                            safe_err,
                            service="imap",
                            cooldown_sec=self._auth_retry_cooldown_sec,
                        )
                        raise _HandledAuthFailure(safe_err) from None
                    await auth_latch.mark_auth_ok(self._conn, auth_cfg, fresh_auth=True, service="imap")

                self._imap = imap
                supports_idle = (
                    cfg.use_idle
                    and not self._idle_disabled_for_server
                    and await asyncio.to_thread(imap_supports_idle, imap)
                )
                if auth_latch.is_latched_for(auth_cfg):
                    await asyncio.to_thread(close_imap_quietly, imap)
                    imap = None
                    await self._wait_until_stopped()
                    return "auth_latched"
                backoff = 2.0
                consecutive_net_errors = 0
                last_status_sig: Optional[Tuple[Tuple[str, ...], str]] = None

                while not self._stop_event.is_set():
                    if auth_latch.is_latched_for(auth_cfg):
                        await asyncio.to_thread(close_imap_quietly, imap)
                        imap = None
                        await self._wait_until_stopped()
                        return "auth_latched"
                    if auth_latch.has_pending_auth_strike(auth_cfg, service="imap"):
                        # Close keep-alive socket immediately so a pending auth strike is re-verified
                        # on a fresh LOGIN after cooldown rather than masked by keep-alive traffic.
                        await asyncio.to_thread(close_imap_quietly, imap)
                        imap = None
                        break
                    self._wake_event.clear()
                    self._async_wake.clear()
                    has_more = await self.sync_once_with_connection(imap, cfg)
                    if auth_latch.is_latched_for(auth_cfg):
                        await asyncio.to_thread(close_imap_quietly, imap)
                        imap = None
                        await self._wait_until_stopped()
                        return "auth_latched"
                    if auth_latch.has_pending_auth_strike(auth_cfg, service="imap"):
                        await asyncio.to_thread(close_imap_quietly, imap)
                        imap = None
                        break

                    eff = self._last_effective_folders or list(cfg.folders or [cfg.folder])
                    use_idle_now = supports_idle and len(eff) == 1
                    mode = "IDLE" if use_idle_now else f"poll/{cfg.poll_interval_sec}s"
                    status_sig = (tuple(eff), mode)
                    if status_sig != last_status_sig:
                        last_status_sig = status_sig
                        await self._conn.report_status(
                            "ok",
                            f"IMAP connected ({cfg.email_address} @ {cfg.imap_host}, {_format_watched_folders_status(eff)}, mode={mode})",
                        )

                    if has_more or self._wake_event.is_set() or self._async_wake.is_set():
                        continue

                    if use_idle_now:
                        idle_done = threading.Event()

                        def _run_idle() -> bool:
                            try:
                                return imap_idle_wait(
                                    imap,
                                    self._stop_event,
                                    wake_event=self._wake_event,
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
                            last_status_sig = (tuple(eff), f"poll/{cfg.poll_interval_sec}s")
                            await self._conn.report_status(
                                "ok",
                                f"IMAP connected ({cfg.email_address}, {_format_watched_folders_status(eff)}, fallback mode=poll/{cfg.poll_interval_sec}s)",
                            )
                    else:
                        # Interval polling: wait poll_interval_sec (waking immediately on stop or watch-rule updates).
                        wait_sec = (
                            self._poll_interval_override_sec
                            if self._poll_interval_override_sec is not None
                            else float(cfg.poll_interval_sec)
                        )
                        wait_res = await _wait_stop_or_wake(
                            self._async_stop,
                            self._async_wake,
                            self._stop_event,
                            wait_sec,
                        )
                        if wait_res == "stop" or self._stop_event.is_set():
                            break
                        if auth_latch.is_latched_for(auth_cfg):
                            await asyncio.to_thread(close_imap_quietly, imap)
                            imap = None
                            await self._wait_until_stopped()
                            return "auth_latched"
                        if auth_latch.has_pending_auth_strike(auth_cfg, service="imap"):
                            await asyncio.to_thread(close_imap_quietly, imap)
                            imap = None
                            break
                        if wait_res == "timeout":
                            await asyncio.to_thread(imap.noop)
            except asyncio.CancelledError:
                self._stop_event.set()
                raise
            except EmailAuthBlockedError as blk:
                if imap is not None:
                    await asyncio.to_thread(close_imap_quietly, imap)
                    imap = None
                if not blk.retryable or auth_latch.is_latched_for(auth_cfg):
                    await self._wait_until_stopped()
                    return "auth_latched"
                rem = auth_latch.strike_cooldown_remaining(auth_cfg)
                wait_s = max(0.05, rem) if rem > 0 else min(0.2, self._auth_retry_cooldown_sec)
                if await self._wait_sleep(wait_s):
                    break
                continue
            except _HandledAuthFailure as handled:
                safe_err = str(handled)
                if imap is not None:
                    await asyncio.to_thread(close_imap_quietly, imap)
                    imap = None
                if auth_latch.is_latched_for(auth_cfg):
                    sys.stderr.write(f"[email] IMAP authentication failed; latching to prevent lockout: {safe_err}\n")
                    sys.stderr.flush()
                    await self._wait_until_stopped()
                    return "auth_latched"
                sys.stderr.write(
                    f"[email] Transient IMAP authentication error (strike 1/{AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS}); "
                    f"re-verifying after {self._auth_retry_cooldown_sec:.0f}s cooldown: {safe_err}\n"
                )
                sys.stderr.flush()
                with contextlib.suppress(Exception):
                    await self._conn.report_status(
                        "degraded",
                        f"Re-verifying IMAP authentication after transient error: {safe_err[:120]}",
                    )
                if await self._wait_sleep(self._auth_retry_cooldown_sec):
                    break
                continue
            except EmailAuthError as auth_exc:
                safe_err = _format_exc_redacted(auth_exc, cfg.password)
                if imap is not None:
                    await asyncio.to_thread(close_imap_quietly, imap)
                    imap = None
                tripped = await auth_latch.record_runtime_auth_failure(
                    self._conn,
                    auth_cfg,
                    safe_err,
                    service="imap",
                    cooldown_sec=self._auth_retry_cooldown_sec,
                )
                if tripped:
                    sys.stderr.write(f"[email] IMAP authentication failed; latching to prevent lockout: {safe_err}\n")
                    sys.stderr.flush()
                    await self._wait_until_stopped()
                    return "auth_latched"
                sys.stderr.write(
                    f"[email] Transient IMAP authentication error (strike 1/{AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS}); "
                    f"re-verifying after {self._auth_retry_cooldown_sec:.0f}s cooldown: {safe_err}\n"
                )
                sys.stderr.flush()
                with contextlib.suppress(Exception):
                    await self._conn.report_status(
                        "degraded",
                        f"Re-verifying IMAP authentication after transient error: {safe_err[:120]}",
                    )
                if await self._wait_sleep(self._auth_retry_cooldown_sec):
                    break
                continue
            except Exception as exc:
                safe_err = _format_exc_redacted(exc, cfg.password)
                sys.stderr.write(f"[email] IMAP loop error: {safe_err}\n")
                sys.stderr.flush()
                consecutive_net_errors += 1
                with contextlib.suppress(Exception):
                    await self._conn.report_status("degraded", f"Reconnecting IMAP: {safe_err[:140]}")
                if max_consecutive_net_errors is not None and consecutive_net_errors >= max_consecutive_net_errors:
                    return "rediscover"
            finally:
                self._imap = None
                if imap is not None:
                    await asyncio.to_thread(close_imap_quietly, imap)

            if self._stop_event.is_set():
                break
            wait_res = await _wait_stop_or_wake(
                self._async_stop,
                self._async_wake,
                self._stop_event,
                backoff,
            )
            if wait_res == "stop":
                break
            if wait_res == "wake":
                backoff = 2.0
            else:
                backoff = min(backoff * 2.0, 60.0)
        return "stopped"

    async def _wait_sleep(self, timeout_sec: float) -> bool:
        """Sleep up to `timeout_sec`, returning True if stopped early."""
        if self._stop_event.is_set():
            return True
        if self._async_stop is not None:
            try:
                await asyncio.wait_for(self._async_stop.wait(), timeout=max(0.01, float(timeout_sec)))
                return True
            except asyncio.TimeoutError:
                return self._stop_event.is_set()
        return await asyncio.to_thread(self._stop_event.wait, max(0.01, float(timeout_sec)))

    async def _wait_until_stopped(self) -> None:
        if self._async_stop is not None:
            await self._async_stop.wait()
        else:
            await asyncio.to_thread(self._stop_event.wait)


class EwsPoller:
    """Background Exchange EWS polling engine with per-folder baselines, hot-reload, and anti-lockout latch."""

    def __init__(
        self,
        connector: YcpConnector,
        store: EmailStateStore,
        *,
        poll_interval_override_sec: Optional[float] = None,
        auth_retry_cooldown_sec: float = AUTH_TRANSIENT_RETRY_COOLDOWN_SEC,
    ) -> None:
        self._conn = connector
        self._store = store
        self._poll_interval_override_sec = poll_interval_override_sec
        self._auth_retry_cooldown_sec = max(0.05, float(auth_retry_cooldown_sec))
        self._stop_event = threading.Event()
        self._wake_event = threading.Event()
        self._async_stop: Optional[asyncio.Event] = None
        self._async_wake: Optional[asyncio.Event] = None
        self._task: Optional[asyncio.Task[None]] = None
        self._catalog_cache: Optional[List[Dict[str, Any]]] = None
        self._catalog_ts: float = 0.0
        self._catalog_rules_version: int = -1
        self._last_effective_folders: List[str] = []

    def stop(self) -> None:
        self._stop_event.set()
        self._wake_event.set()
        if self._async_stop is not None:
            self._async_stop.set()
        if self._async_wake is not None:
            self._async_wake.set()

    def notify_watch_rules_changed(self) -> None:
        self._catalog_rules_version = -1
        self._wake_event.set()
        if self._async_wake is not None:
            self._async_wake.set()

    def start(self, cfg_override: Optional[EmailConfig] = None) -> asyncio.Task[None]:
        if self._task is not None and not self._task.done():
            return self._task
        self._stop_event.clear()
        self._wake_event.clear()
        self._async_stop = asyncio.Event()
        self._async_wake = asyncio.Event()
        self._task = asyncio.create_task(self.run_loop(cfg_override=cfg_override))
        return self._task

    async def _wait_sleep(self, timeout_sec: float) -> bool:
        if self._stop_event.is_set():
            return True
        if self._async_stop is not None:
            try:
                await asyncio.wait_for(self._async_stop.wait(), timeout=max(0.01, float(timeout_sec)))
                return True
            except asyncio.TimeoutError:
                return self._stop_event.is_set()
        return await asyncio.to_thread(self._stop_event.wait, max(0.01, float(timeout_sec)))

    async def _wait_until_stopped(self) -> None:
        if self._async_stop is not None:
            await self._async_stop.wait()
        else:
            await asyncio.to_thread(self._stop_event.wait)

    async def _resolve_effective_folders(self, client: EwsClient, cfg: EmailConfig) -> List[str]:
        await watch_rules_store.ensure_loaded(self._conn)
        rule = watch_rules_store.current_rule(cfg)
        need_catalog = bool(rule["includeSubfolders"] or rule["excludeFolders"])
        catalog: Optional[List[Dict[str, Any]]] = None
        if need_catalog:
            now = time.monotonic()
            if (
                self._catalog_cache is None
                or self._catalog_rules_version != watch_rules_store.version
                or (now - self._catalog_ts) >= FOLDER_CATALOG_TTL_SEC
            ):
                self._catalog_cache = await asyncio.to_thread(client.list_folders, timeout=DEFAULT_IO_TIMEOUT_SEC)
                self._catalog_ts = now
                self._catalog_rules_version = watch_rules_store.version
            catalog = self._catalog_cache

        effective, truncated = expand_watch_folders(
            rule["folders"],
            include_subfolders=bool(rule["includeSubfolders"]),
            exclude_folders=rule["excludeFolders"],
            catalog=catalog,
            protocol="ews",
            max_folders=MAX_WATCHED_FOLDERS,
        )
        if truncated:
            sys.stderr.write(
                f"[email] warning: EWS watched folder list exceeded {MAX_WATCHED_FOLDERS}; capped at {len(effective)} folder(s)\n"
            )
            sys.stderr.flush()
        if not effective:
            effective = [cfg.folder]
        self._last_effective_folders = list(effective)
        return effective

    async def _sync_single_folder_with_client(
        self,
        client: EwsClient,
        cfg: EmailConfig,
        folder: str,
        *,
        is_primary: bool,
    ) -> bool:
        saved_wm = self._store.get_ews_cursor(folder)

        # First startup or newly added folder: 1-call baseline watermark without flooding historical mail.
        if saved_wm is None:
            wm_iso, newest_id = await asyncio.to_thread(
                client.baseline_watermark, folder, timeout=DEFAULT_IO_TIMEOUT_SEC
            )
            self._store.set_ews_cursor(folder, wm_iso, is_primary=is_primary)
            if newest_id:
                self._store.record_ews_seen(newest_id)
            await self._store.save(self._conn)
            return False

        offset = 0
        has_more = False
        unseen_candidates: List[Dict[str, str]] = []
        for _page in range(20):
            candidates, has_more = await asyncio.to_thread(
                client.poll_new_items,
                folder,
                watermark_iso=saved_wm,
                limit=50,
                offset=offset,
                timeout=DEFAULT_IO_TIMEOUT_SEC,
            )
            unseen_candidates = [c for c in candidates if not self._store.has_ews_seen(c["id"])]
            if unseen_candidates or not has_more or not candidates:
                break
            offset += len(candidates)
        if not unseen_candidates:
            return False

        new_ids = [c["id"] for c in unseen_candidates]
        messages = await asyncio.to_thread(
            client.get_items,
            new_ids,
            folder=folder,
            max_body_chars=cfg.max_body_chars,
            timeout=DEFAULT_IO_TIMEOUT_SEC,
        )
        messages.sort(key=lambda m: m.occurred_at_ms)

        cur_wm_dt = parse_ews_datetime(saved_wm)
        cur_wm_iso = saved_wm
        fetched_ids = set()
        dirty = False

        try:
            for msg in messages:
                fetched_ids.add(msg.item_id)
                is_self_sender = bool(msg.from_addr) and (msg.from_addr.lower() == cfg.email_address.lower())
                skip_self_loop = (
                    self._store.has_sent_message_id(msg.message_id)
                    or self._store.has_sent_message_id(msg.bot_msg_id)
                    or (is_self_sender and msg.is_bot_message)
                )
                if not skip_self_loop:
                    to_lower = {a.lower() for a in msg.to_addrs}
                    addressed = is_self_sender or (cfg.email_address.lower() in to_lower)
                    channel_id = msg.reply_to_addr or msg.from_addr or cfg.email_address
                    channel_name = (msg.subject or "(No Subject)")[:200]

                    self._store.record_thread(
                        thread_id=msg.thread_id,
                        root_id=msg.root_id,
                        message_id=msg.message_id,
                        references=msg.references,
                        subject=msg.subject,
                        reply_to=channel_id,
                        sender=msg.from_addr,
                        ews_item_id=msg.item_id,
                        conversation_id=msg.conversation_id,
                        folder=folder,
                    )

                    await self._conn.push_event(
                        event_id=msg.event_id,
                        event_type="email.received",
                        thread_id=msg.thread_id,
                        channel_id=channel_id,
                        channel_type="email",
                        channel_name=channel_name,
                        reply_to_id=msg.in_reply_to or None,
                        is_thread_scoped=True,
                        sender_id=msg.from_addr or "unknown",
                        sender_name=msg.from_name or msg.from_addr or "unknown",
                        sender_role="user",
                        addressed=addressed,
                        priority=msg.priority,
                        text=msg.formatted_text,
                        attachments=msg.attachments,
                        occurred_at=msg.occurred_at_ms,
                        meta={
                            "itemId": msg.item_id,
                            "protocol": "ews",
                            "folder": folder,
                            "conversationId": msg.conversation_id,
                            "messageId": msg.message_id,
                            "inReplyTo": msg.in_reply_to,
                            "references": msg.references,
                            "subject": msg.subject,
                            "from": msg.from_addr,
                            "replyTo": msg.reply_to_addr,
                            "to": msg.to_addrs,
                            "cc": msg.cc_addrs,
                            "date": msg.raw_date,
                        },
                    )
                    if cfg.mark_seen and not msg.is_read:
                        with contextlib.suppress(Exception):
                            await asyncio.to_thread(client.mark_read, msg.item_id, msg.change_key, timeout=10.0)

                self._store.record_ews_seen(msg.item_id)
                msg_dt = parse_ews_datetime(msg.raw_date)
                if msg_dt is not None and (cur_wm_dt is None or msg_dt > cur_wm_dt):
                    cur_wm_dt = msg_dt
                    cur_wm_iso = format_ews_datetime(msg_dt)
                dirty = True

            # Mark any skipped/non-message candidates as seen so we never loop over them.
            for cand in unseen_candidates:
                cid = cand["id"]
                if cid not in fetched_ids:
                    self._store.record_ews_seen(cid)
                    cdt = parse_ews_datetime(cand.get("receivedAt", ""))
                    if cdt is not None and (cur_wm_dt is None or cdt > cur_wm_dt):
                        cur_wm_dt = cdt
                        cur_wm_iso = format_ews_datetime(cdt)
                    dirty = True
        finally:
            if dirty:
                self._store.set_ews_cursor(folder, cur_wm_iso, is_primary=is_primary)
                await self._store.save(self._conn)
        return bool(has_more)

    async def sync_once_with_client(self, client: EwsClient, cfg: EmailConfig) -> bool:
        """Perform one EWS incremental sync cycle across all effective watched folders."""
        await self._store.ensure_loaded(self._conn)
        effective_folders = await self._resolve_effective_folders(client, cfg)

        any_has_more = False
        first_folder_err: Optional[Exception] = None
        succeeded_count = 0

        for idx, folder in enumerate(effective_folders):
            is_primary = idx == 0
            try:
                folder_has_more = await self._sync_single_folder_with_client(
                    client,
                    cfg,
                    folder,
                    is_primary=is_primary,
                )
                succeeded_count += 1
                if folder_has_more:
                    any_has_more = True
            except (EwsAuthError, NtlmAuthError, EmailAuthError):
                raise
            except EwsError as ews_exc:
                if ews_exc.code == "ErrorFolderNotFound":
                    client.invalidate_folder_cache(folder)
                    self._catalog_cache = None
                    if len(effective_folders) > 1:
                        if first_folder_err is None:
                            first_folder_err = ews_exc
                        sys.stderr.write(
                            f"[email] warning: skipping missing watched Exchange folder {folder!r}: {_format_exc_redacted(ews_exc, cfg.password)}\n"
                        )
                        sys.stderr.flush()
                        continue
                raise

        if succeeded_count == 0 and first_folder_err is not None:
            raise first_folder_err
        return any_has_more

    async def sync_once_isolated(self, cfg: EmailConfig) -> None:
        client = make_ews_client(cfg)
        try:
            await self.sync_once_with_client(client, cfg)
        finally:
            await asyncio.to_thread(client.close)

    async def run_loop(
        self,
        *,
        cfg_override: Optional[EmailConfig] = None,
        latch_cfg: Optional[EmailConfig] = None,
        max_consecutive_net_errors: Optional[int] = None,
    ) -> str:
        cfg = cfg_override or load_active_config()
        auth_cfg = latch_cfg or cfg
        if self._async_wake is None:
            self._async_wake = asyncio.Event()
        await auth_latch.ensure_loaded(self._conn, auth_cfg)
        if auth_latch.is_latched_for(auth_cfg):
            with contextlib.suppress(Exception):
                await self._conn.report_status("error", auth_latch.format_status_message())
            await self._wait_until_stopped()
            return "auth_latched"

        host = urllib.parse.urlparse(cfg.ews_url).hostname or cfg.ews_url
        backoff = 2.0
        consecutive_net_errors = 0
        last_status_folders: Optional[Tuple[str, ...]] = None
        client = make_ews_client(cfg)
        _active_pollers.add(self)
        try:
            while not self._stop_event.is_set():
                if auth_latch.is_latched_for(auth_cfg):
                    await asyncio.to_thread(client.close)
                    await self._wait_until_stopped()
                    return "auth_latched"
                if auth_latch.has_pending_auth_strike(auth_cfg, service="ews"):
                    # Drop keep-alive socket immediately so a pending auth strike cannot be masked
                    # by an already-authenticated TCP connection; wait out cooldown then re-verify.
                    await asyncio.to_thread(client.close)
                    last_status_folders = None
                    rem = auth_latch.strike_cooldown_remaining(auth_cfg)
                    if rem > 0:
                        if await self._wait_sleep(rem):
                            break
                        continue
                try:
                    self._wake_event.clear()
                    self._async_wake.clear()
                    async with auth_latch.auth_attempt(self._conn, auth_cfg, service="ews"):
                        try:
                            has_more = await self.sync_once_with_client(client, cfg)
                        except (EwsAuthError, NtlmAuthError, EmailAuthError) as auth_exc:
                            if isinstance(auth_exc, EmailAuthBlockedError):
                                raise
                            safe_err = _format_exc_redacted(auth_exc, cfg.password)
                            await asyncio.to_thread(client.close)
                            await auth_latch.record_runtime_auth_failure(
                                self._conn,
                                auth_cfg,
                                safe_err,
                                service="ews",
                                cooldown_sec=self._auth_retry_cooldown_sec,
                            )
                            raise _HandledAuthFailure(safe_err) from None
                        if client.consume_fresh_auth_flag():
                            await auth_latch.mark_auth_ok(self._conn, auth_cfg, fresh_auth=True, service="ews")

                    consecutive_net_errors = 0
                    backoff = 2.0
                    if auth_latch.is_latched_for(auth_cfg):
                        await asyncio.to_thread(client.close)
                        await self._wait_until_stopped()
                        return "auth_latched"
                    if auth_latch.has_pending_auth_strike(auth_cfg, service="ews"):
                        await asyncio.to_thread(client.close)
                        last_status_folders = None
                        rem = auth_latch.strike_cooldown_remaining(auth_cfg)
                        if rem > 0 and await self._wait_sleep(rem):
                            break
                        continue
                    eff = tuple(self._last_effective_folders or cfg.folders or [cfg.folder])
                    if eff != last_status_folders:
                        last_status_folders = eff
                        await self._conn.report_status(
                            "ok",
                            f"Exchange EWS connected ({cfg.email_address} @ {host}, {_format_watched_folders_status(eff)}, poll/{cfg.poll_interval_sec}s)",
                        )
                    if has_more or self._wake_event.is_set() or self._async_wake.is_set():
                        continue
                    wait_sec = (
                        self._poll_interval_override_sec
                        if self._poll_interval_override_sec is not None
                        else float(cfg.poll_interval_sec)
                    )
                    wait_res = await _wait_stop_or_wake(
                        self._async_stop,
                        self._async_wake,
                        self._stop_event,
                        wait_sec,
                    )
                    if wait_res == "stop":
                        break
                except asyncio.CancelledError:
                    self._stop_event.set()
                    raise
                except EmailAuthBlockedError as blk:
                    await asyncio.to_thread(client.close)
                    last_status_folders = None
                    if not blk.retryable or auth_latch.is_latched_for(auth_cfg):
                        await self._wait_until_stopped()
                        return "auth_latched"
                    rem = auth_latch.strike_cooldown_remaining(auth_cfg)
                    wait_s = max(0.05, rem) if rem > 0 else min(0.2, self._auth_retry_cooldown_sec)
                    if await self._wait_sleep(wait_s):
                        break
                    continue
                except _HandledAuthFailure as handled:
                    safe_err = str(handled)
                    if auth_latch.is_latched_for(auth_cfg):
                        sys.stderr.write(f"[email] Exchange EWS authentication failed; latching to prevent lockout: {safe_err}\n")
                        sys.stderr.flush()
                        await self._wait_until_stopped()
                        return "auth_latched"
                    sys.stderr.write(
                        f"[email] Transient Exchange EWS authentication error (strike 1/{AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS}); "
                        f"re-verifying after {self._auth_retry_cooldown_sec:.0f}s cooldown: {safe_err}\n"
                    )
                    sys.stderr.flush()
                    last_status_folders = None
                    with contextlib.suppress(Exception):
                        await self._conn.report_status(
                            "degraded",
                            f"Re-verifying Exchange EWS authentication after transient error: {safe_err[:120]}",
                        )
                    if await self._wait_sleep(self._auth_retry_cooldown_sec):
                        break
                    continue
                except (EwsAuthError, NtlmAuthError, EmailAuthError) as auth_exc:
                    safe_err = _format_exc_redacted(auth_exc, cfg.password)
                    await asyncio.to_thread(client.close)
                    tripped = await auth_latch.record_runtime_auth_failure(
                        self._conn,
                        auth_cfg,
                        safe_err,
                        service="ews",
                        cooldown_sec=self._auth_retry_cooldown_sec,
                    )
                    if tripped:
                        sys.stderr.write(f"[email] Exchange EWS authentication failed; latching to prevent lockout: {safe_err}\n")
                        sys.stderr.flush()
                        await self._wait_until_stopped()
                        return "auth_latched"
                    sys.stderr.write(
                        f"[email] Transient Exchange EWS authentication error (strike 1/{AUTH_LATCH_MAX_STRIKES_AFTER_SUCCESS}); "
                        f"re-verifying after {self._auth_retry_cooldown_sec:.0f}s cooldown: {safe_err}\n"
                    )
                    sys.stderr.flush()
                    last_status_folders = None
                    with contextlib.suppress(Exception):
                        await self._conn.report_status(
                            "degraded",
                            f"Re-verifying Exchange EWS authentication after transient error: {safe_err[:120]}",
                        )
                    if await self._wait_sleep(self._auth_retry_cooldown_sec):
                        break
                    continue
                except Exception as exc:
                    safe_err = _format_exc_redacted(exc, cfg.password)
                    sys.stderr.write(f"[email] Exchange EWS poll error: {safe_err}\n")
                    sys.stderr.flush()
                    last_status_folders = None
                    self._catalog_cache = None
                    client.invalidate_folder_cache()
                    is_rate_limited = isinstance(exc, EwsError) and exc.code == "HTTP_429"
                    if not is_rate_limited:
                        consecutive_net_errors += 1
                    with contextlib.suppress(Exception):
                        await asyncio.to_thread(client.close)
                    with contextlib.suppress(Exception):
                        await self._conn.report_status("degraded", f"Reconnecting Exchange EWS: {safe_err[:140]}")
                    if max_consecutive_net_errors is not None and consecutive_net_errors >= max_consecutive_net_errors:
                        return "rediscover"
                    if self._stop_event.is_set():
                        break
                    sleep_sec = backoff
                    if isinstance(exc, EwsError) and exc.retry_after_sec is not None:
                        sleep_sec = max(backoff, min(float(exc.retry_after_sec), 300.0))
                    wait_res = await _wait_stop_or_wake(
                        self._async_stop,
                        self._async_wake,
                        self._stop_event,
                        sleep_sec,
                    )
                    if wait_res == "stop":
                        break
                    if wait_res == "wake":
                        backoff = 2.0
                    else:
                        backoff = min(backoff * 2.0, 60.0)
        finally:
            _active_pollers.discard(self)
            await asyncio.to_thread(client.close)
        return "stopped"


# ---------- Foxmail-Style Auto-Discovery & Runtime Endpoint Manager ----------


def _verify_ews_endpoint_blocking(
    cfg: EmailConfig,
    ews_url: str,
    *,
    usernames: Sequence[str],
    budget: AuthBudget,
    deadline: float,
    source: str,
) -> Tuple[Optional[ResolvedEndpoint], Optional[str]]:
    """Verify an EWS URL against 1..2 candidate usernames within the shared AuthBudget.

    Returns `(endpoint, None)` on success, `(None, auth_error_msg)` on auth failure (401/403),
    or raises non-auth network/HTTP errors for caller to try alternate EWS endpoints.
    """
    ssl_ctx = _ews_ssl_context_for(cfg, ews_url)
    last_auth_err: Optional[str] = None
    tried = 0
    for uname in usernames:
        if budget.exhausted:
            break
        rem = deadline - time.monotonic()
        if rem <= 0.3:
            raise TimeoutError("timed out")
        client = EwsClient(
            ews_url,
            username=uname,
            password=cfg.password,
            auth_mode=cfg.ews_auth,
            ssl_context=ssl_ctx,
            secret_redactor=lambda s: redact_secret(s, cfg.password),
        )
        try:
            tried += 1
            for f_name in cfg.folders:
                f_rem = deadline - time.monotonic()
                if f_rem <= 0.3:
                    raise TimeoutError("timed out")
                client.get_folder(f_name, timeout=min(f_rem, 6.0))
            return (
                ResolvedEndpoint(
                    protocol="ews",
                    username=uname,
                    ews_url=ews_url,
                    ews_auth=cfg.ews_auth,
                    source=source,
                ),
                None,
            )
        except (EwsAuthError, NtlmAuthError) as auth_exc:
            budget.record_failure()
            last_auth_err = _format_exc_redacted(auth_exc, cfg.password)
        finally:
            client.close()
    if last_auth_err is not None:
        hint = provider_auth_hint_for(cfg.email_address, host=ews_url, protocol="ews")
        msg = f"Exchange EWS authentication failed at {ews_url} ({last_auth_err}; tried {tried} login format(s))."
        if hint:
            msg = f"{msg} {hint}"
        return None, msg
    return None, None


def _verify_imap_folders_blocking(imap: imaplib.IMAP4, cfg: EmailConfig, deadline: float) -> None:
    """Verify configured IMAP folders (expanding \\Noselect containers when includeSubfolders is true)."""
    target_folders = list(cfg.folders or [cfg.folder])
    if cfg.include_subfolders:
        _clamp_socket_timeout(imap, deadline)
        typ, data = imap.list()
        if typ != "OK":
            raise imaplib.IMAP4.error(f"IMAP LIST failed: {typ}")
        catalog: List[Dict[str, Any]] = []
        for item in data or ():
            parsed = parse_imap_list_item(item)
            if parsed is not None:
                catalog.append(parsed)
        target_folders, _ = expand_watch_folders(
            target_folders,
            include_subfolders=True,
            exclude_folders=[],
            catalog=catalog,
            protocol="imap",
            max_folders=MAX_WATCHED_FOLDERS,
        )
        if not target_folders:
            raise imaplib.IMAP4.error(
                f"Configured folder(s) {cfg.folders!r} matched 0 selectable IMAP mailboxes"
            )
    for f_name in target_folders:
        _clamp_socket_timeout(imap, deadline)
        imap_select_folder(imap, f_name, readonly=not cfg.mark_seen)


def _verify_imap_smtp_endpoint_blocking(
    cfg: EmailConfig,
    ep: ResolvedEndpoint,
    *,
    usernames: Sequence[str],
    budget: AuthBudget,
    deadline: float,
    verify_smtp: bool = True,
) -> ResolvedEndpoint:
    """Verify IMAP (+ optional SMTP) credentials for a candidate endpoint within AuthBudget."""
    last_auth_err: Optional[str] = None
    working_user: Optional[str] = None
    for uname in usernames:
        if budget.exhausted:
            break
        rem = deadline - time.monotonic()
        if rem <= 0.3:
            raise TimeoutError("timed out")
        test_cfg = cfg_with_endpoint(cfg, replace(ep, username=uname))
        imap_budget = min(rem * (0.55 if (verify_smtp and ep.smtp_host) else 0.9), CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC)
        imap_deadline = time.monotonic() + max(0.8, imap_budget)
        imap: Optional[imaplib.IMAP4] = None
        try:
            imap = open_imap_connection(test_cfg, timeout=max(0.8, imap_budget))
            _verify_imap_folders_blocking(imap, test_cfg, imap_deadline)
            working_user = uname
            break
        except EmailAuthError as auth_exc:
            budget.record_failure()
            last_auth_err = _format_exc_redacted(auth_exc, cfg.password)
        finally:
            close_imap_quietly(imap, logout_timeout=CHECK_CONFIG_LOGOUT_TIMEOUT_SEC)

    if working_user is None:
        hint = provider_auth_hint_for(cfg.email_address, host=ep.imap_host, protocol="imap")
        base_msg = last_auth_err or "IMAP authentication failed"
        if hint and hint not in base_msg:
            base_msg = f"{base_msg}. {hint}"
        raise EmailAuthError(
            f"IMAP authentication failed ({ep.imap_host}): {base_msg}",
            attempts=max(1, budget.failed_attempts),
        )

    resolved_ep = replace(ep, username=working_user)
    if verify_smtp and resolved_ep.smtp_host:
        rem = deadline - time.monotonic()
        if rem < CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC:
            raise TimeoutError("SMTP verification timed out (discovery consumed the timeout budget)")
        smtp_cfg = cfg_with_endpoint(cfg, resolved_ep)
        smtp: Optional[smtplib.SMTP] = None
        try:
            smtp = _open_smtp_connection(smtp_cfg, timeout=min(rem, CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC))
        except smtplib.SMTPAuthenticationError as smtp_auth:
            budget.record_failure()
            err = _format_exc_redacted(smtp_auth, cfg.password)
            hint = provider_auth_hint_for(cfg.email_address, host=resolved_ep.smtp_host, protocol="imap")
            msg = f"SMTP authentication failed ({resolved_ep.smtp_host}): {err}"
            if hint:
                msg = f"{msg}. {hint}"
            raise EmailAuthError(msg, attempts=max(1, budget.failed_attempts)) from None
        except Exception as smtp_exc:
            err = _format_exc_redacted(smtp_exc, cfg.password)
            raise RuntimeError(f"SMTP connection failed ({resolved_ep.smtp_host}:{resolved_ep.smtp_port}): {err}") from None
        finally:
            close_smtp_quietly(smtp, quit_timeout=CHECK_CONFIG_LOGOUT_TIMEOUT_SEC)

    return resolved_ep


def discover_and_resolve_endpoint(
    cfg: EmailConfig,
    *,
    budget_sec: float = CHECK_CONFIG_AUTO_TOTAL_TIMEOUT_SEC,
    verify_live: bool = True,
    max_auth_attempts: int = 2,
) -> ResolvedEndpoint:
    """Resolve mail protocol & server settings (explicit, preset, MX, EWS, Autodiscover, Autoconfig, probes).

    Enforces `AuthBudget(max_failed_attempts=max_auth_attempts)` so wrong passwords can NEVER lock out corporate AD.
    """
    deadline = time.monotonic() + max(1.0, float(budget_sec))
    budget = AuthBudget(max_failed_attempts=max(1, int(max_auth_attempts)))

    # 1. Explicit Exchange EWS URL -> 0 auto-discovery probes.
    if cfg.explicit_ews_url:
        ssl_ctx = _ews_ssl_context_for(cfg, cfg.ews_url)
        nb_domain = ""
        dns_domain = ""
        if not cfg.explicit_username:
            # 0-credential probe to read NTLM Type 2 NetBIOS domain before spending any auth attempt.
            probe_client = NtlmHttpClient(cfg.ews_url, ssl_context=ssl_ctx)
            try:
                rem = deadline - time.monotonic()
                if rem > 0.6:
                    probe = probe_client.probe_unauthenticated(
                        timeout=min(2.5, rem * 0.4),
                        fetch_ntlm_challenge=True,
                    )
                    chal = probe.get("challenge")
                    if chal is not None:
                        nb_domain = chal.nb_domain
                        dns_domain = chal.dns_domain
            except Exception:
                pass
            finally:
                probe_client.close()
        usernames = build_candidate_usernames(
            cfg.email_address,
            explicit_username=cfg.username if cfg.explicit_username else "",
            nb_domain=nb_domain,
            dns_domain=dns_domain,
            protocol="ews",
        )
        if not verify_live:
            return ResolvedEndpoint(
                protocol="ews",
                username=usernames[0],
                ews_url=cfg.ews_url,
                ews_auth=cfg.ews_auth,
                source="explicit",
            )
        ep, auth_err = _verify_ews_endpoint_blocking(
            cfg,
            cfg.ews_url,
            usernames=usernames,
            budget=budget,
            deadline=deadline,
            source="explicit",
        )
        if ep is not None:
            return ep
        if auth_err:
            raise EmailAuthError(auth_err, attempts=max(1, budget.failed_attempts))
        raise RuntimeError(f"Exchange EWS verification failed at {cfg.ews_url}")

    # 2. Explicit IMAP host -> 0 auto-discovery probes (strict backward compatibility).
    if cfg.explicit_imap_host:
        ep = ResolvedEndpoint(
            protocol="imap",
            username=cfg.username,
            imap_host=cfg.imap_host,
            imap_port=cfg.imap_port,
            imap_security=cfg.imap_security,
            smtp_host=cfg.smtp_host,
            smtp_port=cfg.smtp_port,
            smtp_security=cfg.smtp_security,
            needs_imap_id=cfg.needs_imap_id,
            source="explicit",
        )
        if not verify_live:
            return ep
        return _verify_imap_smtp_endpoint_blocking(
            cfg, ep, usernames=[cfg.username], budget=budget, deadline=deadline, verify_smtp=bool(cfg.smtp_host)
        )

    # 3. Foxmail-style Auto-Discovery (Phase A unauthenticated -> Phase B budgeted verification).
    ssl_ctx = build_ssl_context(cfg.ca_bundle_path)
    rem_a = deadline - time.monotonic()
    phase_a_timeout = min(3.0, max(0.8, rem_a * 0.35))
    phase_a: PhaseAResult = phase_a_discover_unauthenticated(
        cfg.email_address,
        protocol=cfg.protocol,
        ssl_context=ssl_ctx,
        timeout_sec=phase_a_timeout,
    )

    # 3a. Built-in provider preset or verified MX cloud preset.
    preset: Optional[ProviderPreset] = phase_a.preset or phase_a.mx_preset
    if preset is not None and cfg.protocol != "ews":
        source_tag = f"preset:{preset.name}" if phase_a.preset is not None else f"mx:{preset.name}"
        ep = ResolvedEndpoint(
            protocol="imap",
            username=cfg.username if cfg.explicit_username else cfg.email_address,
            imap_host=preset.imap_host,
            imap_port=preset.imap_port,
            imap_security=preset.imap_security,
            smtp_host=cfg.smtp_host or preset.smtp_host,
            smtp_port=cfg.smtp_port if cfg.explicit_smtp_host else preset.smtp_port,
            smtp_security=cfg.smtp_security if cfg.explicit_smtp_host else preset.smtp_security,
            needs_imap_id=preset.needs_imap_id,
            source=source_tag,
        )
        if not verify_live:
            return ep
        return _verify_imap_smtp_endpoint_blocking(
            cfg, ep, usernames=[ep.username], budget=budget, deadline=deadline, verify_smtp=True
        )

    # 3b. Exchange EWS direct candidates (skip POX Autodiscover when direct /EWS/Exchange.asmx replied 401!).
    if cfg.protocol in ("auto", "ews") and phase_a.ews_candidates:
        last_ews_net_err: Optional[Exception] = None
        for cand in phase_a.ews_candidates:
            nb = cand.challenge.nb_domain if cand.challenge is not None else ""
            dns = cand.challenge.dns_domain if cand.challenge is not None else ""
            usernames = build_candidate_usernames(
                cfg.email_address,
                explicit_username=cfg.username if cfg.explicit_username else "",
                nb_domain=nb,
                dns_domain=dns,
                protocol="ews",
            )
            if not verify_live:
                return ResolvedEndpoint(
                    protocol="ews",
                    username=usernames[0],
                    ews_url=cand.ews_url,
                    ews_auth=cfg.ews_auth,
                    source="ews-direct",
                )
            try:
                ep, auth_err = _verify_ews_endpoint_blocking(
                    cfg,
                    cand.ews_url,
                    usernames=usernames,
                    budget=budget,
                    deadline=deadline,
                    source="ews-direct",
                )
                if ep is not None:
                    return ep
                if auth_err:
                    # Anti-lockout rule: NEVER fall back to IMAP after Exchange EWS 401/403!
                    raise EmailAuthError(auth_err, attempts=max(1, budget.failed_attempts))
            except EmailAuthError:
                raise
            except Exception as exc:
                last_ews_net_err = exc
                continue
        if cfg.protocol == "ews" and last_ews_net_err is not None and not phase_a.autodiscover_candidates:
            raise RuntimeError(
                f"Exchange EWS discovery failed: {_format_exc_redacted(last_ews_net_err, cfg.password)}"
            ) from None

    # 3c. Exchange POX Autodiscover (only when no direct EWS endpoint succeeded).
    if cfg.protocol in ("auto", "ews") and phase_a.autodiscover_candidates:
        for ac in phase_a.autodiscover_candidates:
            if budget.exhausted:
                break
            nb = ac.challenge.nb_domain if ac.challenge is not None else ""
            dns = ac.challenge.dns_domain if ac.challenge is not None else ""
            usernames = build_candidate_usernames(
                cfg.email_address,
                explicit_username=cfg.username if cfg.explicit_username else "",
                nb_domain=nb,
                dns_domain=dns,
                protocol="ews",
            )
            discovered_url: Optional[str] = None
            working_user: Optional[str] = None
            last_ad_auth_err: Optional[str] = None
            for uname in usernames:
                if budget.exhausted:
                    break
                rem = deadline - time.monotonic()
                if rem <= 0.4:
                    raise TimeoutError("timed out")
                try:
                    url_found = fetch_autodiscover_ews_url(
                        ac.url,
                        email_address=cfg.email_address,
                        username=uname,
                        password=cfg.password,
                        auth_mode=cfg.ews_auth,
                        ssl_context=ssl_ctx,
                        timeout=min(rem, 4.5),
                    )
                    if url_found:
                        discovered_url = url_found
                        working_user = uname
                        break
                except NtlmAuthError as auth_exc:
                    budget.record_failure()
                    last_ad_auth_err = _format_exc_redacted(auth_exc, cfg.password)
                except Exception:
                    break
            if last_ad_auth_err and discovered_url is None:
                hint = provider_auth_hint_for(cfg.email_address, host=ac.url, protocol="ews")
                msg = f"Exchange Autodiscover authentication failed at {ac.url} ({last_ad_auth_err})."
                if hint:
                    msg = f"{msg} {hint}"
                # Anti-lockout rule: NEVER fall back to IMAP after Exchange Autodiscover 401/403!
                raise EmailAuthError(msg, attempts=max(1, budget.failed_attempts))
            if discovered_url and working_user:
                if not verify_live:
                    return ResolvedEndpoint(
                        protocol="ews",
                        username=working_user,
                        ews_url=discovered_url,
                        ews_auth=cfg.ews_auth,
                        source="autodiscover",
                    )
                ep, auth_err = _verify_ews_endpoint_blocking(
                    cfg,
                    discovered_url,
                    usernames=[working_user],
                    budget=budget,
                    deadline=deadline,
                    source="autodiscover",
                )
                if ep is not None:
                    return ep
                if auth_err:
                    raise EmailAuthError(auth_err, attempts=max(1, budget.failed_attempts))

    # 3d. Mozilla Autoconfig or IMAP/SMTP Banner Probes.
    if cfg.protocol in ("auto", "imap"):
        ac_imap = phase_a.autoconfig.get("imap") if isinstance(phase_a.autoconfig, dict) else None
        ac_smtp = phase_a.autoconfig.get("smtp") if isinstance(phase_a.autoconfig, dict) else None
        imap_host = ""
        imap_port = 993
        imap_sec = "ssl"
        source = "autoconfig"
        if isinstance(ac_imap, dict) and ac_imap.get("host"):
            imap_host = str(ac_imap["host"])
            imap_port = int(ac_imap.get("port") or 993)
            imap_sec = str(ac_imap.get("security") or "ssl")
        elif phase_a.imap_candidates:
            top_i = phase_a.imap_candidates[0]
            imap_host = top_i.host
            imap_port = top_i.port
            imap_sec = top_i.security
            source = "probe"

        if imap_host:
            smtp_host = ""
            smtp_port = 465
            smtp_sec = "ssl"
            if cfg.explicit_smtp_host:
                smtp_host = cfg.smtp_host
                smtp_port = cfg.smtp_port
                smtp_sec = cfg.smtp_security
            elif isinstance(ac_smtp, dict) and ac_smtp.get("host"):
                smtp_host = str(ac_smtp["host"])
                smtp_port = int(ac_smtp.get("port") or 465)
                smtp_sec = str(ac_smtp.get("security") or "ssl")
            elif phase_a.smtp_candidates:
                top_s = phase_a.smtp_candidates[0]
                smtp_host = top_s.host
                smtp_port = top_s.port
                smtp_sec = top_s.security

            usernames = build_candidate_usernames(
                cfg.email_address,
                explicit_username=cfg.username if cfg.explicit_username else "",
                protocol="imap",
            )
            ep = ResolvedEndpoint(
                protocol="imap",
                username=usernames[0],
                imap_host=imap_host,
                imap_port=imap_port,
                imap_security=imap_sec,
                smtp_host=smtp_host,
                smtp_port=smtp_port,
                smtp_security=smtp_sec,
                needs_imap_id=needs_netease_imap_id(imap_host),
                source=source,
            )
            if not verify_live:
                return ep
            return _verify_imap_smtp_endpoint_blocking(
                cfg, ep, usernames=usernames, budget=budget, deadline=deadline, verify_smtp=bool(smtp_host)
            )

    domain = cfg.email_address.rsplit("@", 1)[1] if "@" in cfg.email_address else cfg.email_address
    if cfg.protocol == "ews":
        raise ValueError(
            f"Could not auto-discover an Exchange EWS endpoint for domain '{domain}'. "
            f"Open Advanced settings and set Exchange EWS URL (for example, https://webmail.{domain}/EWS/Exchange.asmx)."
        )
    raise ValueError(
        f"Could not auto-discover mail servers for domain '{domain}'. "
        f"Open Advanced settings to enter your Exchange EWS URL or IMAP/SMTP server hosts."
    )


class EndpointManager:
    """Manages runtime resolved endpoints with KV persistence (never storing passwords) and split-horizon recovery."""

    def __init__(self) -> None:
        self._fp: Optional[str] = None
        self._ep: Optional[ResolvedEndpoint] = None
        self._lock = asyncio.Lock()

    def reset_for_tests(self) -> None:
        self._fp = None
        self._ep = None

    def cached_protocol_for(self, cfg: EmailConfig) -> Optional[str]:
        """Return known protocol ('imap' or 'ews') from explicit settings or in-memory cache without I/O."""
        if cfg.explicit_imap_host:
            return "imap"
        if cfg.explicit_ews_url:
            return "ews"
        if self._ep is not None and self._fp == discovery_config_fingerprint(cfg):
            return self._ep.protocol
        return None

    async def invalidate(self, connector: YcpConnector) -> None:
        async with self._lock:
            self._fp = None
            self._ep = None
            with contextlib.suppress(Exception):
                await connector.kv_set(KV_DISCOVERED_KEY, None)

    async def resolve_runtime(
        self,
        connector: YcpConnector,
        cfg: EmailConfig,
        *,
        caller_holds_gate: bool = False,
    ) -> EmailConfig:
        # Fast path for explicit IMAP configurations (0 discovery / KV overhead).
        if cfg.explicit_imap_host:
            return replace(cfg, protocol="imap")
        # Fast path for explicit EWS configurations with explicit username.
        if cfg.explicit_ews_url and cfg.explicit_username:
            return replace(cfg, protocol="ews")

        fp = discovery_config_fingerprint(cfg)
        if self._fp == fp and self._ep is not None:
            return cfg_with_endpoint(cfg, self._ep)

        async with self._lock:
            if self._fp == fp and self._ep is not None:
                return cfg_with_endpoint(cfg, self._ep)

            # Check KV cache first (zero mail-server calls when already discovered).
            if not cfg.explicit_ews_url:
                try:
                    raw = await connector.kv_get(KV_DISCOVERED_KEY)
                    if raw:
                        data = json.loads(raw)
                        if isinstance(data, dict) and data.get("fp") == fp and isinstance(data.get("endpoint"), dict):
                            cached_ep = ResolvedEndpoint.from_dict(data["endpoint"])
                            if cached_ep is not None:
                                self._fp = fp
                                self._ep = cached_ep
                                return cfg_with_endpoint(cfg, cached_ep)
                except Exception:
                    pass

            async def _run_discovery() -> ResolvedEndpoint:
                max_attempts = (
                    1
                    if (auth_latch.is_cooldown_probe_pending() or auth_latch.has_pending_auth_strike(cfg))
                    else 2
                )
                ep_local = await asyncio.to_thread(
                    discover_and_resolve_endpoint,
                    cfg,
                    budget_sec=CHECK_CONFIG_AUTO_TOTAL_TIMEOUT_SEC,
                    verify_live=True,
                    max_auth_attempts=max_attempts,
                )
                await auth_latch.mark_auth_ok(connector, cfg, fresh_auth=True, service=ep_local.protocol)
                return ep_local

            if caller_holds_gate:
                ep = await _run_discovery()
            else:
                async with auth_latch.auth_attempt(connector, cfg):
                    try:
                        ep = await _run_discovery()
                    except EmailAuthBlockedError:
                        raise
                    except EmailAuthError as auth_exc:
                        safe_msg = _format_exc_redacted(auth_exc, cfg.password)
                        await auth_latch.record_runtime_auth_failure(
                            connector,
                            cfg,
                            safe_msg,
                            strikes=max(1, int(getattr(auth_exc, "attempts", 1))),
                        )
                        raise _HandledAuthFailure(safe_msg) from None

            self._fp = fp
            self._ep = ep
            if not cfg.explicit_ews_url:
                payload = json.dumps(
                    {"v": 1, "fp": fp, "endpoint": ep.to_dict()},
                    ensure_ascii=False,
                    separators=(",", ":"),
                )
                with contextlib.suppress(Exception):
                    await connector.kv_set(KV_DISCOVERED_KEY, payload)
            return cfg_with_endpoint(cfg, ep)


endpoint_manager = EndpointManager()


class MailRuntimePoller:
    """Unified background poller dispatching to EWS or IMAP with auth-latch & split-horizon re-discovery."""

    def __init__(
        self,
        connector: YcpConnector,
        store: EmailStateStore,
        *,
        idle_renew_sec: float = IMAP_IDLE_RENEW_SEC,
        poll_interval_override_sec: Optional[float] = None,
        auth_retry_cooldown_sec: float = AUTH_TRANSIENT_RETRY_COOLDOWN_SEC,
    ) -> None:
        self._conn = connector
        self._store = store
        self._idle_renew_sec = idle_renew_sec
        self._poll_interval_override_sec = poll_interval_override_sec
        self._auth_retry_cooldown_sec = max(0.05, float(auth_retry_cooldown_sec))
        self._stop_event = threading.Event()
        self._async_stop: Optional[asyncio.Event] = None
        self._task: Optional[asyncio.Task[None]] = None
        self._active_sub: Optional[Any] = None
        self._lifecycle_lock: Optional[asyncio.Lock] = None
        self._lifecycle_lock_loop: Optional[asyncio.AbstractEventLoop] = None

    def _get_lifecycle_lock(self) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._lifecycle_lock is None or self._lifecycle_lock_loop is not loop:
            self._lifecycle_lock = asyncio.Lock()
            self._lifecycle_lock_loop = loop
        return self._lifecycle_lock

    def stop(self) -> None:
        self._stop_event.set()
        if self._async_stop is not None:
            self._async_stop.set()
        if self._active_sub is not None:
            with contextlib.suppress(Exception):
                self._active_sub.stop()

    def notify_watch_rules_changed(self) -> None:
        if self._active_sub is not None:
            with contextlib.suppress(Exception):
                self._active_sub.notify_watch_rules_changed()

    def start(self) -> asyncio.Task[None]:
        if self._task is not None and not self._task.done():
            return self._task
        self._stop_event.clear()
        self._async_stop = asyncio.Event()
        if hasattr(self._conn, "_spawn_task"):
            self._task = self._conn._spawn_task(self.run_loop())
        else:
            self._task = asyncio.create_task(self.run_loop())
        return self._task

    async def ensure_started(self) -> asyncio.Task[None]:
        async with self._get_lifecycle_lock():
            return self.start()

    async def restart(self) -> asyncio.Task[None]:
        async with self._get_lifecycle_lock():
            prev = self._task
            if prev is not None and not prev.done():
                self.stop()
                try:
                    await asyncio.wait_for(prev, timeout=3.0)
                except asyncio.TimeoutError:
                    prev.cancel()
                    with contextlib.suppress(BaseException):
                        await prev
                except BaseException:
                    pass
            self._task = None
            return self.start()

    async def _wait_sleep(self, timeout_sec: float) -> bool:
        if self._stop_event.is_set():
            return True
        if self._async_stop is not None:
            try:
                await asyncio.wait_for(self._async_stop.wait(), timeout=max(0.01, float(timeout_sec)))
                return True
            except asyncio.TimeoutError:
                return self._stop_event.is_set()
        return await asyncio.to_thread(self._stop_event.wait, max(0.01, float(timeout_sec)))

    async def _wait_until_stopped(self) -> None:
        if self._async_stop is not None:
            await self._async_stop.wait()
        else:
            await asyncio.to_thread(self._stop_event.wait)

    async def run_loop(self) -> None:
        try:
            base_cfg = load_active_config()
        except ValueError as exc:
            await self._conn.report_status("degraded", f"Email connector configuration incomplete: {exc}")
            return

        await auth_latch.ensure_loaded(self._conn, base_cfg)
        if auth_latch.is_latched_for(base_cfg):
            with contextlib.suppress(Exception):
                await self._conn.report_status("error", auth_latch.format_status_message())
            await self._wait_until_stopped()
            return

        backoff = 2.0
        while not self._stop_event.is_set():
            try:
                eff_cfg = await endpoint_manager.resolve_runtime(self._conn, base_cfg, caller_holds_gate=False)
            except EmailAuthBlockedError as blk:
                if not blk.retryable or auth_latch.is_latched_for(base_cfg):
                    await self._wait_until_stopped()
                    return
                rem = auth_latch.strike_cooldown_remaining(base_cfg)
                wait_s = max(0.05, rem) if rem > 0 else min(0.2, self._auth_retry_cooldown_sec)
                if await self._wait_sleep(wait_s):
                    return
                continue
            except _HandledAuthFailure as handled:
                safe_err = str(handled)
                if auth_latch.is_latched_for(base_cfg):
                    sys.stderr.write(f"[email] Startup authentication failed; latching to prevent lockout: {safe_err}\n")
                    sys.stderr.flush()
                    await self._wait_until_stopped()
                    return
                with contextlib.suppress(Exception):
                    await self._conn.report_status(
                        "degraded",
                        f"Re-verifying mail authentication after transient error: {safe_err[:120]}",
                    )
                if await self._wait_sleep(self._auth_retry_cooldown_sec):
                    return
                continue
            except EmailAuthError as auth_exc:
                safe_err = _format_exc_redacted(auth_exc, base_cfg.password)
                tripped = await auth_latch.record_runtime_auth_failure(
                    self._conn,
                    base_cfg,
                    safe_err,
                    cooldown_sec=self._auth_retry_cooldown_sec,
                    strikes=max(1, int(getattr(auth_exc, "attempts", 1))),
                )
                if tripped:
                    sys.stderr.write(f"[email] Startup authentication failed; latching to prevent lockout: {safe_err}\n")
                    sys.stderr.flush()
                    await self._wait_until_stopped()
                    return
                with contextlib.suppress(Exception):
                    await self._conn.report_status(
                        "degraded",
                        f"Re-verifying mail authentication after transient error: {safe_err[:120]}",
                    )
                if await self._wait_sleep(self._auth_retry_cooldown_sec):
                    return
                continue
            except asyncio.CancelledError:
                self._stop_event.set()
                raise
            except Exception as exc:
                safe_err = _format_exc_redacted(exc, base_cfg.password)
                sys.stderr.write(f"[email] Endpoint resolution error: {safe_err}\n")
                sys.stderr.flush()
                with contextlib.suppress(Exception):
                    await self._conn.report_status("degraded", f"Discovering mail server: {safe_err[:140]}")
                if self._async_stop is not None:
                    try:
                        await asyncio.wait_for(self._async_stop.wait(), timeout=backoff)
                        return
                    except asyncio.TimeoutError:
                        pass
                else:
                    await asyncio.sleep(backoff)
                backoff = min(backoff * 2.0, 60.0)
                continue

            backoff = 2.0
            max_net_errs = None if base_cfg.is_explicit_mode else 2
            if eff_cfg.protocol == "ews":
                sub: Any = EwsPoller(
                    self._conn,
                    self._store,
                    poll_interval_override_sec=self._poll_interval_override_sec,
                    auth_retry_cooldown_sec=self._auth_retry_cooldown_sec,
                )
            else:
                sub = ImapPoller(
                    self._conn,
                    self._store,
                    idle_renew_sec=self._idle_renew_sec,
                    poll_interval_override_sec=self._poll_interval_override_sec,
                    auth_retry_cooldown_sec=self._auth_retry_cooldown_sec,
                )
            sub._async_stop = self._async_stop
            sub._stop_event = self._stop_event
            self._active_sub = sub
            try:
                outcome = await sub.run_loop(
                    cfg_override=eff_cfg,
                    latch_cfg=base_cfg,
                    max_consecutive_net_errors=max_net_errs,
                )
            finally:
                self._active_sub = None

            if outcome in ("stopped", "auth_latched") or self._stop_event.is_set():
                return
            if outcome == "rediscover" and not base_cfg.is_explicit_mode:
                sys.stderr.write("[email] Consecutive network errors in auto mode; invalidating cached endpoint to re-discover\n")
                sys.stderr.flush()
                await endpoint_manager.invalidate(self._conn)


poller = MailRuntimePoller(conn, state_store)
_active_pollers: set[Any] = set()


def _notify_all_pollers_watch_rules_changed() -> None:
    poller.notify_watch_rules_changed()
    for p in list(_active_pollers):
        with contextlib.suppress(Exception):
            p.notify_watch_rules_changed()


def _infer_known_service(base_cfg: EmailConfig, *, outbound: bool = False) -> Optional[str]:
    proto = endpoint_manager.cached_protocol_for(base_cfg)
    if proto == "ews":
        return "ews"
    if proto == "imap":
        return "smtp" if outbound else "imap"
    return None


@contextlib.asynccontextmanager
async def _runtime_mail_session(*, for_outbox: bool = False, outbound: bool = False):
    """Load base config, enforce persistent AuthLatch + single-flight gate, and resolve runtime endpoint."""
    try:
        base_cfg = load_active_config()
    except ValueError as exc:
        if for_outbox:
            raise OutboxError(f"Invalid email configuration: {exc}", disposition="permanent") from exc
        raise

    svc_hint = _infer_known_service(base_cfg, outbound=(for_outbox or outbound))
    try:
        async with auth_latch.auth_attempt(conn, base_cfg, service=svc_hint):
            try:
                eff_cfg = await endpoint_manager.resolve_runtime(conn, base_cfg, caller_holds_gate=True)
            except EmailAuthBlockedError:
                raise
            except EmailAuthError as auth_exc:
                safe_msg = _format_exc_redacted(auth_exc, base_cfg.password)
                await auth_latch.record_runtime_auth_failure(
                    conn,
                    base_cfg,
                    safe_msg,
                    strikes=max(1, int(getattr(auth_exc, "attempts", 1))),
                )
                raise
            except Exception as exc:
                if for_outbox:
                    raise OutboxError(_format_exc_redacted(exc, base_cfg.password), disposition="retryable") from exc
                raise
            yield base_cfg, eff_cfg
    except EmailAuthBlockedError as blk:
        if for_outbox:
            raise OutboxError(
                str(blk),
                disposition="retryable" if blk.retryable else "permanent",
                retry_after_sec=blk.retry_after_sec,
            ) from None
        raise
    except OutboxError:
        raise
    except EmailAuthError as auth_exc:
        if for_outbox:
            tripped = auth_latch.is_latched_for(base_cfg)
            raise OutboxError(
                _format_exc_redacted(auth_exc, base_cfg.password),
                disposition="permanent" if tripped else "retryable",
                retry_after_sec=None if tripped else int(AUTH_TRANSIENT_RETRY_COOLDOWN_SEC),
            ) from None
        raise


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


def _send_ews_blocking(
    cfg: EmailConfig,
    *,
    to_addrs: List[str],
    cc_addrs: List[str],
    subject: str,
    body: str,
    message_id: str,
    in_reply_to: Optional[str] = None,
    references: Sequence[str] = (),
) -> str:
    client = make_ews_client(cfg)
    try:
        return client.send_message(
            to_addrs=to_addrs,
            cc_addrs=cc_addrs,
            subject=subject,
            body_text=body,
            in_reply_to=in_reply_to,
            references=references,
            bot_msg_id=message_id,
            timeout=DEFAULT_IO_TIMEOUT_SEC,
        )
    finally:
        client.close()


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
    latch_cfg: Optional[EmailConfig] = None,
) -> str:
    """Validate headers strictly, send over EWS or SMTP, and persist Message-ID in bounded sent LRU."""
    auth_cfg = latch_cfg or cfg
    is_ews = cfg.protocol == "ews" or (cfg.explicit_ews_url and not cfg.imap_host)
    if not is_ews and not cfg.smtp_host:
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

    # Record Message-ID before outbound send so a fast echo is immediately recognized as self-sent.
    try:
        await state_store.ensure_loaded(conn)
    except Exception as exc:
        raise OutboxError(f"Failed to load persisted email state: {exc}", disposition="retryable") from exc
    state_store.record_sent_message_id(msg_id)
    try:
        if is_ews:
            await asyncio.to_thread(
                _send_ews_blocking,
                cfg,
                to_addrs=clean_to,
                cc_addrs=clean_cc,
                subject=clean_subject,
                body=body,
                message_id=msg_id,
                in_reply_to=clean_in_reply_to,
                references=clean_refs,
            )
        else:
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
        await auth_latch.mark_auth_ok(conn, auth_cfg, fresh_auth=True, service="ews" if is_ews else "smtp")
    except OutboxError:
        state_store.remove_sent_message_id(msg_id)
        raise
    except (EwsAuthError, NtlmAuthError) as auth_exc:
        state_store.remove_sent_message_id(msg_id)
        safe_msg = _format_exc_redacted(auth_exc, cfg.password)
        tripped = await auth_latch.record_runtime_auth_failure(conn, auth_cfg, safe_msg, service="ews")
        raise OutboxError(
            f"Exchange EWS authentication failed: {safe_msg}",
            disposition="permanent" if tripped else "retryable",
            retry_after_sec=None if tripped else int(AUTH_TRANSIENT_RETRY_COOLDOWN_SEC),
        ) from None
    except EwsError as ews_exc:
        state_store.remove_sent_message_id(msg_id)
        safe_msg = _format_exc_redacted(ews_exc, cfg.password)
        raise OutboxError(
            f"Exchange EWS delivery failed: {safe_msg}",
            disposition="permanent" if ews_exc.permanent else "retryable",
            retry_after_sec=ews_exc.retry_after_sec,
        ) from None
    except smtplib.SMTPAuthenticationError as smtp_auth:
        state_store.remove_sent_message_id(msg_id)
        safe_msg = _format_exc_redacted(smtp_auth, cfg.password)
        tripped = await auth_latch.record_runtime_auth_failure(conn, auth_cfg, safe_msg, service="smtp")
        raise OutboxError(
            f"SMTP authentication failed: {safe_msg}",
            disposition="permanent" if tripped else "retryable",
            retry_after_sec=None if tripped else int(AUTH_TRANSIENT_RETRY_COOLDOWN_SEC),
        ) from None
    except Exception as exc:
        state_store.remove_sent_message_id(msg_id)
        if is_ews:
            raise OutboxError(
                f"Exchange EWS delivery failed: {_format_exc_redacted(exc, cfg.password)}",
                disposition="retryable",
            ) from None
        raise _classify_smtp_error(exc, cfg.password) from exc

    if thread_id:
        existing_thread = state_store.get_thread(thread_id)
        existing_folder = str((existing_thread or {}).get("folder") or "").strip()
        if is_ews:
            # Exchange generates the real RFC 5322 InternetMessageId server-side;
            # keep `msg_id` strictly in `sent_ids` for self-loop detection so
            # follow-up EWS replies thread against the real inbound Message-ID.
            state_store.record_thread(
                thread_id=thread_id,
                root_id=root_id or (clean_refs[0] if clean_refs else ""),
                message_id="",
                references=clean_refs,
                subject=clean_subject,
                reply_to=clean_to[0],
                folder="" if existing_folder else cfg.folder,
            )
        else:
            state_store.record_thread(
                thread_id=thread_id,
                root_id=root_id or (clean_refs[0] if clean_refs else msg_id),
                message_id=msg_id,
                references=clean_refs,
                subject=clean_subject,
                reply_to=clean_to[0],
                folder="" if existing_folder else cfg.folder,
            )
    await state_store.save(conn)
    return msg_id


def _has_meta_recipients(raw: Any) -> bool:
    if raw is None:
        return False
    if isinstance(raw, str):
        return bool(raw.strip())
    if isinstance(raw, (list, tuple)):
        return any(str(item).strip() for item in raw if item is not None)
    return bool(str(raw).strip())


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
    async with _runtime_mail_session(for_outbox=True) as (base_cfg, cfg):
        return await _handle_outbox_with_cfg(env, base_cfg, cfg)


async def _handle_outbox_with_cfg(env: Dict[str, Any], base_cfg: EmailConfig, cfg: EmailConfig) -> Optional[str]:
    if cfg.protocol != "ews" and not cfg.smtp_host:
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
            if _has_meta_recipients(raw_meta_to):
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
            latch_cfg=base_cfg,
        )

    # action in ("send", "notify", "confirm")
    try:
        if _has_meta_recipients(raw_meta_to):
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
        latch_cfg=base_cfg,
    )


# ---------- Resources: context/read & media/fetch (Short-Lived Isolated IMAP) ----------


def _context_read_blocking(
    cfg: EmailConfig,
    *,
    thread_id: str,
    channel_id: str,
    cached_uids: Sequence[int],
    folder: str,
    limit: int,
    cursor_offset: int,
) -> Dict[str, Any]:
    imap = open_imap_connection(cfg, timeout=DEFAULT_IO_TIMEOUT_SEC)
    try:
        uv = imap_select_folder(imap, folder, readonly=True)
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
                folder=folder,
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


def _context_read_ews_blocking(
    cfg: EmailConfig,
    *,
    cached_item_ids: Sequence[str],
    channel_id: str,
    folder: str,
    limit: int,
    cursor_offset: int,
) -> Tuple[Dict[str, Any], bool]:
    client = make_ews_client(cfg)
    try:
        res = client.get_thread_messages(
            cached_item_ids=cached_item_ids,
            channel_id=channel_id,
            folder=folder,
            limit=limit,
            cursor_offset=cursor_offset,
            max_body_chars=cfg.max_body_chars,
            timeout=DEFAULT_IO_TIMEOUT_SEC,
        )
        return res, client.consume_fresh_auth_flag()
    finally:
        client.close()


@conn.on_context
async def handle_context(params: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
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
        thread_folder = str((thread_meta or {}).get("folder") or "").strip() or cfg.folder
        svc = "ews" if cfg.protocol == "ews" else "imap"
        try:
            if cfg.protocol == "ews":
                cached_ews_ids = list(thread_meta.get("ewsItemIds") or []) if thread_meta else []
                res, did_fresh_auth = await asyncio.to_thread(
                    _context_read_ews_blocking,
                    cfg,
                    cached_item_ids=cached_ews_ids,
                    channel_id=channel_id,
                    folder=thread_folder,
                    limit=limit,
                    cursor_offset=cursor_offset,
                )
                if did_fresh_auth:
                    await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
                return res
            cached_uids = list(thread_meta.get("uids") or []) if thread_meta else []
            res = await asyncio.to_thread(
                _context_read_blocking,
                cfg,
                thread_id=thread_id,
                channel_id=channel_id,
                cached_uids=cached_uids,
                folder=thread_folder,
                limit=limit,
                cursor_offset=cursor_offset,
            )
            await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return res
        except EmailAuthBlockedError:
            raise
        except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
            await auth_latch.record_runtime_auth_failure(
                conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
            )
            raise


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


def _media_fetch_ews_blocking(cfg: EmailConfig, *, attachment_id: str, max_bytes: int) -> Dict[str, Any]:
    client = make_ews_client(cfg)
    try:
        return client.get_attachment(attachment_id, max_bytes=max_bytes, timeout=DEFAULT_IO_TIMEOUT_SEC)
    finally:
        client.close()


@conn.on_media
async def handle_media(params: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
        fetch_ref = validate_no_crlf_nul(str(params.get("fetchRef") or ""), "fetchRef").strip()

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

        svc = "ews" if cfg.protocol == "ews" else "imap"
        try:
            if fetch_ref.startswith("ews:"):
                att_id = fetch_ref[4:].strip()
                if not att_id:
                    raise ValueError("Invalid EWS fetchRef (missing attachment ID)")
                if cfg.protocol != "ews":
                    raise ValueError("EWS fetchRef requires an Exchange EWS email connection")
                res = await asyncio.to_thread(
                    _media_fetch_ews_blocking,
                    cfg,
                    attachment_id=att_id,
                    max_bytes=max_bytes,
                )
                await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
                return res

            folder, uid, part_idx = _parse_media_ref(fetch_ref, cfg.folder)
            if cfg.protocol == "ews":
                raise ValueError("Invalid fetchRef for Exchange EWS (expected 'ews:<attachment_id>')")
            res = await asyncio.to_thread(
                _media_fetch_blocking,
                cfg,
                folder=folder,
                uid=uid,
                part_idx=part_idx,
                max_bytes=max_bytes,
            )
            await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return res
        except EmailAuthBlockedError:
            raise
        except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
            await auth_latch.record_runtime_auth_failure(
                conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
            )
            raise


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
    decoded = decode_imap_utf7(raw_name)
    return {
        "name": raw_name,
        "displayName": decoded,
        "path": decoded,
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


def _list_folders_ews_blocking(cfg: EmailConfig) -> Dict[str, Any]:
    client = make_ews_client(cfg)
    try:
        return {"folders": client.list_folders(timeout=DEFAULT_IO_TIMEOUT_SEC)}
    finally:
        client.close()


@conn.mcp_tool(
    name="email_list_folders",
    domain="folder",
    description="List available mailbox folders (with hierarchy paths and unread counts) for the configured email account (Exchange EWS or IMAP).",
    read_only=True,
    input_schema={"type": "object", "properties": {}},
)
async def tool_list_folders(_inp: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
        svc = "ews" if cfg.protocol == "ews" else "imap"
        try:
            if cfg.protocol == "ews":
                res = await asyncio.to_thread(_list_folders_ews_blocking, cfg)
            else:
                res = await asyncio.to_thread(_list_folders_blocking, cfg)
            await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return res
        except EmailAuthBlockedError:
            raise
        except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
            await auth_latch.record_runtime_auth_failure(
                conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
            )
            raise


async def _fetch_live_folder_catalog(cfg: EmailConfig) -> List[Dict[str, Any]]:
    if cfg.protocol == "ews":
        res = await asyncio.to_thread(_list_folders_ews_blocking, cfg)
    else:
        res = await asyncio.to_thread(_list_folders_blocking, cfg)
    return list(res.get("folders") or [])


def _format_available_folder_summary(catalog: Sequence[Dict[str, Any]], *, protocol: str) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    for entry in catalog:
        item: Dict[str, Any] = {
            "path": _canonical_folder_name(entry, protocol=protocol),
            "displayName": str(entry.get("displayName") or entry.get("name") or ""),
        }
        if "totalCount" in entry:
            item["totalCount"] = int(entry.get("totalCount") or 0)
        if "unreadCount" in entry:
            item["unreadCount"] = int(entry.get("unreadCount") or 0)
        if entry.get("flags"):
            item["flags"] = list(entry["flags"])
        out.append(item)
    return out


@conn.mcp_tool(
    name="email_get_watch_folders",
    domain="watch_rule",
    description=(
        "Get the current inbound email watch-folder rules, the resolved list of monitored folders, "
        "and (by default) all available mailbox folders."
    ),
    read_only=True,
    input_schema={
        "type": "object",
        "properties": {
            "include_available_folders": {
                "type": "boolean",
                "description": "If true (default), include all available mailbox folders with paths and unread counts.",
            },
        },
    },
)
async def tool_get_watch_folders(inp: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
        raw_inc_avail = inp.get("include_available_folders")
        if raw_inc_avail is None:
            raw_inc_avail = inp.get("includeAvailableFolders")
        include_avail = True if raw_inc_avail is None else bool(raw_inc_avail)
        svc = "ews" if cfg.protocol == "ews" else "imap"

        try:
            await watch_rules_store.ensure_loaded(conn)
            rule = watch_rules_store.current_rule(cfg)
            catalog: Optional[List[Dict[str, Any]]] = None
            if include_avail or rule["includeSubfolders"] or rule["excludeFolders"]:
                catalog = await _fetch_live_folder_catalog(cfg)
            effective, truncated = expand_watch_folders(
                rule["folders"],
                include_subfolders=bool(rule["includeSubfolders"]),
                exclude_folders=rule["excludeFolders"],
                catalog=catalog,
                protocol=cfg.protocol,
                max_folders=MAX_WATCHED_FOLDERS,
            )
            result: Dict[str, Any] = {
                "source": rule["source"],
                "protocol": cfg.protocol,
                "folders": rule["folders"],
                "includeSubfolders": rule["includeSubfolders"],
                "excludeFolders": rule["excludeFolders"],
                "effectiveFolders": effective,
                "truncated": truncated,
                "maxWatchedFolders": MAX_WATCHED_FOLDERS,
                "configDefault": {
                    "folders": list(cfg.folders or [cfg.folder]),
                    "includeSubfolders": bool(cfg.include_subfolders),
                },
                "updatedAt": rule["updatedAt"],
            }
            if include_avail and catalog is not None:
                result["availableFolders"] = _format_available_folder_summary(catalog, protocol=cfg.protocol)
            if catalog is not None:
                await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return result
        except EmailAuthBlockedError:
            raise
        except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
            await auth_latch.record_runtime_auth_failure(
                conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
            )
            raise


@conn.mcp_tool(
    name="email_set_watch_folders",
    domain="watch_rule",
    description=(
        "Configure which mailbox folders are monitored for incoming emails delivered to the bot. "
        "Supports replace/add/remove/reset modes, optional subfolder expansion, and exclusion lists. "
        "Persists across restarts and applies immediately without restarting the connector."
    ),
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "mode": {
                "type": "string",
                "enum": ["replace", "add", "remove", "reset"],
                "description": (
                    "Update mode: 'replace' (default) sets the watched folder list; "
                    "'add' appends folders; 'remove' removes folders (or excludes an expanded subfolder); "
                    "'reset' clears runtime overrides and reverts to connector config defaults."
                ),
            },
            "folders": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Mailbox folder paths or display names (for example, ['INBOX', 'INBOX/Alerts', 'Security']).",
            },
            "include_subfolders": {
                "type": "boolean",
                "description": "If true, also watch all nested subfolders under the watched folders (up to the 10-folder cap).",
            },
            "exclude_folders": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Optional folder paths or names to exclude (for example, ['INBOX/Promotions']).",
            },
        },
    },
)
async def tool_set_watch_folders(inp: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
        return await _tool_set_watch_folders_with_cfg(inp, base_cfg, cfg)


async def _tool_set_watch_folders_with_cfg(inp: Dict[str, Any], base_cfg: EmailConfig, cfg: EmailConfig) -> Dict[str, Any]:
    svc = "ews" if cfg.protocol == "ews" else "imap"
    raw_mode = inp.get("mode")
    mode = "replace" if raw_mode is None or not str(raw_mode).strip() else str(raw_mode).strip().lower()
    if mode not in ("replace", "add", "remove", "reset"):
        raise ValueError(f"Invalid mode {raw_mode!r}; expected one of 'replace', 'add', 'remove', or 'reset'")

    raw_inc_sub = inp.get("include_subfolders")
    if raw_inc_sub is None:
        raw_inc_sub = inp.get("includeSubfolders")
    has_inc_sub = raw_inc_sub is not None
    if has_inc_sub and not isinstance(raw_inc_sub, bool):
        raise ValueError("include_subfolders must be a boolean")

    raw_folders = inp.get("folders")
    has_folders = raw_folders is not None

    raw_excludes = inp.get("exclude_folders")
    if raw_excludes is None:
        raw_excludes = inp.get("excludeFolders")
    has_excludes = raw_excludes is not None

    try:
        if mode == "reset":
            async with watch_rules_store._mutation_lock:
                rule = await watch_rules_store.clear_rule(conn, cfg)
                _notify_all_pollers_watch_rules_changed()
            catalog: Optional[List[Dict[str, Any]]] = None
            if rule["includeSubfolders"] or rule["excludeFolders"]:
                catalog = await _fetch_live_folder_catalog(cfg)
                await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            effective, truncated = expand_watch_folders(
                rule["folders"],
                include_subfolders=bool(rule["includeSubfolders"]),
                exclude_folders=rule["excludeFolders"],
                catalog=catalog,
                protocol=cfg.protocol,
                max_folders=MAX_WATCHED_FOLDERS,
            )
            return {
                "updated": True,
                "mode": "reset",
                "source": rule["source"],
                "folders": rule["folders"],
                "includeSubfolders": rule["includeSubfolders"],
                "excludeFolders": rule["excludeFolders"],
                "effectiveFolders": effective,
                "truncated": truncated,
                "maxWatchedFolders": MAX_WATCHED_FOLDERS,
                "note": "Reset to connector config defaults and applied immediately.",
            }

        req_folders = (
            parse_folder_list(raw_folders, field_name="folders", allow_empty=True, default=())
            if has_folders
            else None
        )
        req_excludes = (
            parse_folder_list(raw_excludes, field_name="exclude_folders", allow_empty=True, default=())
            if has_excludes
            else None
        )

        if mode == "replace" and req_folders is None and not has_inc_sub and req_excludes is None:
            raise ValueError(
                "Provide at least one of 'folders', 'include_subfolders', or 'exclude_folders' (or use mode='reset')"
            )
        if mode == "replace" and req_folders is not None and not req_folders:
            raise ValueError("folders cannot be empty in mode='replace'")
        if mode in ("add", "remove") and not req_folders:
            raise ValueError(f"folders is required and cannot be empty for mode={mode!r}")

        # Fetch live folder catalog outside the mutation lock so concurrent reads don't stall I/O,
        # then serialize read -> merge -> validate -> KV write -> notify atomically under _mutation_lock.
        catalog = await _fetch_live_folder_catalog(cfg)
        avail_paths = [_canonical_folder_name(e, protocol=cfg.protocol) for e in catalog]
        avail_hint = ", ".join(avail_paths[:25]) + (" ..." if len(avail_paths) > 25 else "")

        def _require_catalog_folder(name: str, *, allow_noselect: bool) -> str:
            entry = resolve_folder_in_catalog(name, catalog, protocol=cfg.protocol)
            if entry is None:
                raise ValueError(
                    f"Mailbox folder {name!r} not found. Available folders: {avail_hint or '(none)'}"
                )
            canon = _canonical_folder_name(entry, protocol=cfg.protocol)
            if cfg.protocol == "imap" and _is_imap_noselect(entry) and not allow_noselect:
                raise ValueError(
                    f"Folder {canon!r} is non-selectable (\\Noselect); select a child folder or set include_subfolders=true"
                )
            return canon

        def _canonicalize_existing_list(items: Sequence[str]) -> List[str]:
            out_list: List[str] = []
            seen_keys: set[str] = set()
            for item in items:
                try:
                    entry = resolve_folder_in_catalog(item, catalog, protocol=cfg.protocol)
                except ValueError:
                    entry = None
                canon = _canonical_folder_name(entry, protocol=cfg.protocol) if entry is not None else item
                if canon.lower() not in seen_keys:
                    seen_keys.add(canon.lower())
                    out_list.append(canon)
            return out_list

        async with watch_rules_store._mutation_lock:
            await watch_rules_store.ensure_loaded(conn)
            cur_rule = watch_rules_store.current_rule(cfg)
            new_include_sub = bool(raw_inc_sub) if has_inc_sub else bool(cur_rule["includeSubfolders"])

            # Normalize exclusions against catalog where possible so canonical path matching stays consistent.
            if req_excludes is not None:
                new_excludes = _canonicalize_existing_list(req_excludes)
            else:
                new_excludes = _canonicalize_existing_list(cur_rule["excludeFolders"])

            cur_folders = _canonicalize_existing_list(cur_rule["folders"])
            if mode == "replace":
                if req_folders is not None:
                    new_folders = []
                    seen_nf: set[str] = set()
                    for f in req_folders:
                        canon = _require_catalog_folder(f, allow_noselect=new_include_sub)
                        if canon.lower() not in seen_nf:
                            seen_nf.add(canon.lower())
                            new_folders.append(canon)
                else:
                    new_folders = cur_folders
            elif mode == "add":
                new_folders = list(cur_folders)
                seen_nf = {f.lower() for f in new_folders}
                added_keys: set[str] = set()
                for f in req_folders or ():
                    canon = _require_catalog_folder(f, allow_noselect=new_include_sub)
                    added_keys.add(canon.lower())
                    if canon.lower() not in seen_nf:
                        seen_nf.add(canon.lower())
                        new_folders.append(canon)
                # If user explicitly adds a folder that was previously excluded, un-exclude it automatically.
                if added_keys and new_excludes:
                    new_excludes = [ex for ex in new_excludes if ex.lower() not in added_keys]
            else:
                # mode == "remove"
                cur_eff, _ = expand_watch_folders(
                    cur_folders,
                    include_subfolders=new_include_sub,
                    exclude_folders=new_excludes,
                    catalog=catalog,
                    protocol=cfg.protocol,
                    max_folders=None,
                )
                cur_eff_keys = {f.lower() for f in cur_eff}
                new_folders = list(cur_folders)
                seen_ex = {ex.lower() for ex in new_excludes}
                for f in req_folders or ():
                    entry = resolve_folder_in_catalog(f, catalog, protocol=cfg.protocol)
                    canon = _canonical_folder_name(entry, protocol=cfg.protocol) if entry is not None else f
                    targets = {f.lower(), canon.lower()}
                    matched_base = [bf for bf in new_folders if bf.lower() in targets]
                    if matched_base:
                        new_folders = [bf for bf in new_folders if bf.lower() not in targets]
                    elif new_include_sub and canon.lower() in cur_eff_keys:
                        # Removing an auto-expanded subfolder translates cleanly into adding it to exclude_folders.
                        if canon.lower() not in seen_ex:
                            seen_ex.add(canon.lower())
                            new_excludes.append(canon)
                    else:
                        raise ValueError(
                            f"Folder {f!r} is not currently watched (watched folders: {', '.join(cur_folders)})"
                        )
                if not new_folders:
                    raise ValueError(
                        "Cannot remove all watched folders; at least one watched folder must remain."
                    )

            effective, _ = expand_watch_folders(
                new_folders,
                include_subfolders=new_include_sub,
                exclude_folders=new_excludes,
                catalog=catalog,
                protocol=cfg.protocol,
                max_folders=None,
            )
            if not effective:
                raise ValueError(
                    "Watch rules matched 0 selectable mailbox folders; adjust folders or exclude_folders."
                )
            if len(effective) > MAX_WATCHED_FOLDERS:
                preview = ", ".join(effective[:15]) + (" ..." if len(effective) > 15 else "")
                raise ValueError(
                    f"Watch rules matched {len(effective)} folders, exceeding the safety limit of {MAX_WATCHED_FOLDERS}. "
                    f"Select specific folders or exclude folders to stay within {MAX_WATCHED_FOLDERS}. Matched: {preview}"
                )

            saved = await watch_rules_store.set_rule(
                conn,
                folders=new_folders,
                include_subfolders=new_include_sub,
                exclude_folders=new_excludes,
            )
            _notify_all_pollers_watch_rules_changed()
            await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return {
                "updated": True,
                "mode": mode,
                "source": saved["source"],
                "folders": saved["folders"],
                "includeSubfolders": saved["includeSubfolders"],
                "excludeFolders": saved["excludeFolders"],
                "effectiveFolders": effective,
                "maxWatchedFolders": MAX_WATCHED_FOLDERS,
                "updatedAt": saved["updatedAt"],
                "note": (
                    "Applied immediately without restart. Newly added folders start from their latest email "
                    "(historical emails are not re-pushed)."
                ),
            }
    except EmailAuthBlockedError:
        raise
    except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
        await auth_latch.record_runtime_auth_failure(
            conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
        )
        raise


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
                    "itemId": str(uid),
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


def _search_emails_ews_blocking(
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
    if since:
        # Validate date syntax consistently with IMAP mode before building AQS/Restriction.
        format_imap_since_date(since)
    client = make_ews_client(cfg)
    try:
        return client.search_messages(
            query=query,
            sender=sender,
            subject=subject,
            unseen=unseen,
            since=since,
            folder=folder,
            limit=limit,
            timeout=DEFAULT_IO_TIMEOUT_SEC,
        )
    finally:
        client.close()


@conn.mcp_tool(
    name="email_search",
    domain="mail",
    description="Search emails in a mailbox folder by query text, sender, subject, unread status, or date.",
    read_only=True,
    input_schema={
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Free-text search term matched against message text."},
            "from": {"type": "string", "description": "Sender address or display name filter."},
            "subject": {"type": "string", "description": "Subject substring filter."},
            "unseen": {"type": "boolean", "description": "Only match unread messages."},
            "since": {"type": "string", "description": "Match messages on or after date (YYYY-MM-DD or DD-Mon-YYYY)."},
            "folder": {"type": "string", "description": "Mailbox folder name (defaults to configured folder)."},
            "limit": {"type": "integer", "description": "Maximum number of results to return (1..50, default 20)."},
        },
    },
)
async def tool_search_emails(inp: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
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

        svc = "ews" if cfg.protocol == "ews" else "imap"
        try:
            if cfg.protocol == "ews":
                res = await asyncio.to_thread(
                    _search_emails_ews_blocking,
                    cfg,
                    query=query,
                    sender=sender,
                    subject=subject,
                    unseen=unseen,
                    since=since,
                    folder=folder,
                    limit=limit,
                )
                await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
                return res
            res = await asyncio.to_thread(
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
            await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return res
        except EmailAuthBlockedError:
            raise
        except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
            await auth_latch.record_runtime_auth_failure(
                conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
            )
            raise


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
            "itemId": str(uid),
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


def _read_email_ews_blocking(cfg: EmailConfig, *, item_id: str, folder: str) -> Dict[str, Any]:
    client = make_ews_client(cfg)
    try:
        items = client.get_items(
            [item_id],
            folder=folder,
            max_body_chars=cfg.max_body_chars,
            timeout=DEFAULT_IO_TIMEOUT_SEC,
        )
        if not items:
            raise ValueError(f"Exchange email itemId {item_id!r} not found")
        m = items[0]
        return {
            "itemId": m.item_id,
            "folder": folder,
            "messageId": m.message_id,
            "inReplyTo": m.in_reply_to or None,
            "references": m.references,
            "threadId": m.thread_id,
            "from": m.from_addr,
            "fromName": m.from_name,
            "to": m.to_addrs,
            "cc": m.cc_addrs,
            "subject": m.subject,
            "date": m.raw_date,
            "occurredAt": m.occurred_at_ms,
            "body": m.body,
            "attachments": m.attachments,
        }
    finally:
        client.close()


@conn.mcp_tool(
    name="email_read",
    domain="mail",
    description="Read the full decoded body and attachment metadata of an email by itemId or IMAP uid without marking it read.",
    read_only=True,
    input_schema={
        "type": "object",
        "properties": {
            "uid": {"type": "integer", "description": "IMAP UID of the email (for IMAP mailboxes)."},
            "itemId": {"type": "string", "description": "Email itemId returned by email_search (works for both Exchange EWS and IMAP)."},
            "folder": {"type": "string", "description": "Mailbox folder name (defaults to configured folder)."},
        },
    },
)
async def tool_read_email(inp: Dict[str, Any]) -> Dict[str, Any]:
    async with _runtime_mail_session() as (base_cfg, cfg):
        raw_uid = inp.get("uid")
        raw_item_id = inp.get("itemId")
        if raw_item_id is None:
            raw_item_id = inp.get("item_id")
        folder = validate_folder(inp.get("folder"), cfg.folder)
        svc = "ews" if cfg.protocol == "ews" else "imap"

        try:
            if cfg.protocol == "ews":
                item_id = validate_no_crlf_nul(str(raw_item_id or ""), "itemId").strip()
                if not item_id:
                    raise ValueError("itemId is required to read an email over Exchange EWS")
                res = await asyncio.to_thread(_read_email_ews_blocking, cfg, item_id=item_id, folder=folder)
                await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
                return res

            if raw_uid is None and raw_item_id is not None and str(raw_item_id).strip():
                raw_uid = str(raw_item_id).strip()
            if isinstance(raw_uid, bool) or raw_uid is None:
                raise ValueError("uid (or itemId) must be a positive integer")
            try:
                uid = int(raw_uid)
            except (TypeError, ValueError) as exc:
                raise ValueError("uid (or itemId) must be a positive integer") from exc
            if uid < 1:
                raise ValueError("uid (or itemId) must be a positive integer")
            res = await asyncio.to_thread(_read_email_blocking, cfg, uid=uid, folder=folder)
            await auth_latch.mark_auth_ok(conn, base_cfg, fresh_auth=True, service=svc)
            return res
        except EmailAuthBlockedError:
            raise
        except (EmailAuthError, EwsAuthError, NtlmAuthError) as auth_exc:
            await auth_latch.record_runtime_auth_failure(
                conn, base_cfg, _format_exc_redacted(auth_exc, base_cfg.password), service=svc
            )
            raise


@conn.mcp_tool(
    name="email_send",
    domain="mail",
    description="Send a plain-text email (over Exchange EWS or SMTP) with optional CC and reply threading headers.",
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
    async with _runtime_mail_session(outbound=True) as (base_cfg, cfg):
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
            latch_cfg=base_cfg,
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
    try:
        base_cfg = load_active_config()
    except ValueError:
        await poller.ensure_started()
        return
    if await auth_latch.try_cooldown_unlatch_on_reconnect(conn, base_cfg):
        await poller.restart()
    else:
        await poller.ensure_started()


@conn.on_shutdown
async def on_shutdown() -> None:
    poller.stop()
    task = poller._task
    if task is not None and not task.done():
        task.cancel()
        with contextlib.suppress(asyncio.CancelledError, Exception):
            await asyncio.wait_for(task, timeout=2.0)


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
    """Validate config and verify live Exchange EWS or IMAP/SMTP authentication without leaking secrets."""
    cfg_dict = raw_cfg if isinstance(raw_cfg, dict) else (conn.config if isinstance(conn.config, dict) else {})
    raw_password = str(cfg_dict.get("password") or os.environ.get("EMAIL_PASSWORD") or "")
    try:
        cfg = EmailConfig.from_dict(cfg_dict)
    except ValueError as exc:
        return 1, {"ok": False, "error": redact_secret(str(exc), raw_password)}

    # Explicit IMAP host fast path (0 auto-discovery probes; exact wall-clock budget split).
    if cfg.explicit_imap_host:
        deadline = time.monotonic() + CHECK_CONFIG_TOTAL_TIMEOUT_SEC
        imap_budget = _compute_check_config_imap_timeout(bool(cfg.smtp_host))
        imap_deadline = time.monotonic() + imap_budget
        active_imap: List[Optional[imaplib.IMAP4]] = [None]

        def _probe_imap() -> None:
            imap: Optional[imaplib.IMAP4] = None
            try:
                imap = open_imap_connection(cfg, timeout=imap_budget)
                active_imap[0] = imap
                _verify_imap_folders_blocking(imap, cfg, imap_deadline)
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
            if isinstance(exc, EmailAuthError):
                hint = provider_auth_hint_for(cfg.email_address, host=cfg.imap_host, protocol="imap")
                if hint and hint not in err:
                    err = f"{err}. {hint}"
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
                "detail": f"IMAP ({cfg.imap_host}, {_format_watched_folders_status(cfg.folders)}) and SMTP ({cfg.smtp_host}) credentials verified",
            }

        return 0, {
            "ok": True,
            "detail": f"IMAP ({cfg.imap_host}, {_format_watched_folders_status(cfg.folders)}) credentials verified (read-only; SMTP not configured)",
        }

    # Explicit Exchange EWS or Foxmail-style 2-field Auto-Discovery path.
    total_budget = CHECK_CONFIG_TOTAL_TIMEOUT_SEC if cfg.explicit_ews_url else CHECK_CONFIG_AUTO_TOTAL_TIMEOUT_SEC
    try:
        ep = _run_phase_with_wall_clock_budget(
            lambda: discover_and_resolve_endpoint(cfg, budget_sec=total_budget, verify_live=True),
            budget_sec=total_budget + 0.5,
        )
    except Exception as exc:
        err = _format_exc_redacted(exc, cfg.password)
        return 1, {"ok": False, "error": err}

    if ep.protocol == "ews":
        ews_host = urllib.parse.urlparse(ep.ews_url).hostname or ep.ews_url
        return 0, {
            "ok": True,
            "detail": (
                f"Exchange EWS ({ews_host}, {_format_watched_folders_status(cfg.folders)}, user={ep.username}, "
                f"source={ep.source}) credentials verified"
            ),
        }
    if ep.smtp_host:
        return 0, {
            "ok": True,
            "detail": (
                f"IMAP ({ep.imap_host}:{ep.imap_port}, {_format_watched_folders_status(cfg.folders)}) and "
                f"SMTP ({ep.smtp_host}:{ep.smtp_port}) credentials verified (source={ep.source})"
            ),
        }
    return 0, {
        "ok": True,
        "detail": (
            f"IMAP ({ep.imap_host}:{ep.imap_port}, {_format_watched_folders_status(cfg.folders)}) credentials verified "
            f"(read-only; source={ep.source})"
        ),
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
