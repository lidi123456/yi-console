#!/usr/bin/env python3
"""Official Jira (Cloud & Server/Data Center) Connector for Yi Console (YCP v1.0).

Zero third-party dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`
and `extensions/sdks/python/yi_mcp_bridge.py`):
- Jira Cloud (`cloud_basic`): REST API v3 with HTTP Basic Auth (`email:apiToken`),
  mandatory `POST /rest/api/3/search/jql` (`nextPageToken` pagination, never legacy `/rest/api/3/search`),
  and bidirectional Atlassian Document Format (ADF) <-> Markdown/text conversion.
- Jira Server / Data Center (`server_pat`): REST API v2 with Bearer PAT Auth,
  `POST /rest/api/2/search` (`startAt` pagination), plain text/Wiki descriptions & comments,
  optional sub-path base URLs, and custom CA bundles.
- Incremental polling with startup baseline sync, dynamic KV-backed watch rules with incremental
  seed-only baseline on scope expansion, self-authored comment filtering, priority -> YCP routing
  priority / severity mapping, and bounded LRU KV persistence (< 32 KiB).
- Outbound issue comments (`on_outbox`), paginated issue/comment context reading (`context/read`),
  `--check-config` credential & non-executing external command verification, built-in `jira` MCP
  server (11 tools), and optional warm external stdio MCP federation mounted as `jira_ext`.
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import email.utils
import ipaddress
import json
import math
import os
import re
import shutil
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import OrderedDict
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Set, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError, YcpConnector  # noqa: E402
from yi_mcp_bridge import (  # noqa: E402
    BridgeRuntimeConfig,
    McpBridgeManager,
    StatusAggregator,
    StdioMcpUpstream,
    build_sanitized_subprocess_env,
    parse_cli_args,
    validate_cli_command,
)

PROMPT_HINT = """Jira (Cloud & Server/Data Center) connector.
- Inbound ticket events (`jira.issue.assigned`, `jira.issue.status_changed`, `jira.issue.updated`, `jira.comment.created`) are scoped per issue (`thread.id = "jira:<ISSUE-KEY>"`, `isThreadScoped: true`, `channelType: "ticket"`).
- Outbound replies post comments directly onto the target Jira issue (automatically formatted as ADF on Jira Cloud v3 or plain text on Server/DC v2).
- Exposes a built-in MCP server `jira` (discover tools progressively via `yi_mcp` `mcp_guide("jira")`): list projects (`jira_list_projects`), search users (`jira_search_users`), search issues (`jira_search`), read issue details (`jira_get_issue`), create issues (`jira_create_issue`), inspect transitions (`jira_get_transitions`), add comments (`jira_add_comment`), transition workflow status (`jira_transition_issue`), update allowed fields (`jira_update_issue`), and inspect/update runtime watch rules (`jira_get_watch_rules`, `jira_set_watch_rules`).
- When `mcpMode` is set to `external`, an optional warm third-party Jira MCP server mounts separately as `jira_ext` (`mcp_guide("jira_ext")`) while keeping `jira` stable.
"""

conn = YcpConnector(
    name="jira",
    version="1.0.0",
    capabilities=["inbox", "outbox", "mcp", "resources.context"],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="jira",
    mcp_description="Jira Cloud & Server/DC MCP server (projects, users, JQL search, get/create/update/transition/comment issues, dynamic watch rules)",
)

def resolve_jira_tool_domain(name: str, raw_tool: Optional[Dict[str, Any]] = None) -> str:
    """Classify a Jira MCP tool into its semantic Jira domain (connector-owned rules)."""
    del raw_tool
    norm = name.strip().lower()
    if norm.startswith("jira_"):
        norm = norm[len("jira_"):]
    tokens = set(t for t in re.split(r"[^a-z0-9]+", norm) if t)
    if not tokens:
        return "other"
    if "watch" in tokens and ("rule" in tokens or "rules" in tokens):
        return "watch_rule"
    if tokens & {"sprint", "sprints"}:
        return "sprint"
    if tokens & {"board", "boards", "agile", "backlog"}:
        return "board"
    if tokens & {"epic", "epics"}:
        return "epic"
    if tokens & {"comment", "comments"}:
        return "comment"
    if tokens & {"worklog", "worklogs", "timetracking"}:
        return "worklog"
    if tokens & {"version", "versions", "release", "releases"}:
        return "version"
    if tokens & {"attachment", "attachments", "image", "images", "media"}:
        return "attachment"
    if tokens & {"link", "links", "remotelink", "remotelinks"}:
        return "link"
    if tokens & {"user", "users", "watcher", "watchers", "assignee"}:
        return "user"
    if tokens & {"field", "fields", "priority", "priorities", "status", "statuses", "issuetype", "issuetypes", "metadata", "createmeta"}:
        return "field"
    if tokens & {"issue", "issues", "transition", "transitions", "search", "jql", "changelog", "changelogs", "subtask", "subtasks"}:
        return "issue"
    if tokens & {"project", "projects", "component", "components"}:
        return "project"
    return "other"


status_aggregator = StatusAggregator(conn)
bridge_manager = McpBridgeManager(conn, status_aggregator, domain_resolver=resolve_jira_tool_domain)

# Optional: users can attach extra standard MCP servers via config.extraMcpServers
for _extra in (conn.config.get("extraMcpServers") or []):
    if isinstance(_extra, dict) and _extra.get("name"):
        conn.expose_mcp_server(_extra)

# ---------- Constants & Validation Regexes ----------

AUTH_MODE_CLOUD_BASIC = "cloud_basic"
AUTH_MODE_SERVER_PAT = "server_pat"
VALID_AUTH_MODES = frozenset({AUTH_MODE_CLOUD_BASIC, AUTH_MODE_SERVER_PAT})

MCP_MODE_BUILTIN = "builtin"
MCP_MODE_EXTERNAL = "external"
VALID_MCP_MODES = frozenset({MCP_MODE_BUILTIN, MCP_MODE_EXTERNAL})
DEFAULT_EXTERNAL_MCP_COMMAND = "uvx"
DEFAULT_EXTERNAL_MCP_PACKAGE = "mcp-atlassian==0.24.10"
_UVX_BASENAMES = frozenset({"uvx", "uvx.exe", "uvx.cmd", "uvx.bat"})
EXTERNAL_MCP_SERVER_NAME = "jira_ext"
EXTERNAL_MCP_DESCRIPTION = "External Jira MCP server via stdio bridge (extended Jira tools)"

KV_WATCH_RULES_KEY = "jira_watch_rules_v1"
MAX_WATCH_PROJECTS = 20
VALID_WATCH_RULE_MODES = frozenset({"replace", "add_projects", "remove_projects", "reset"})

DEFAULT_JQL = "assignee = currentUser() OR watcher = currentUser() ORDER BY updated DESC"
DEFAULT_POLL_INTERVAL_SEC = 45
MIN_POLL_INTERVAL_SEC = 15
MAX_POLL_INTERVAL_SEC = 3600
DEFAULT_MAX_ISSUES_PER_POLL = 30
MIN_MAX_ISSUES_PER_POLL = 1
MAX_MAX_ISSUES_PER_POLL = 100

SEARCH_FIELDS: Tuple[str, ...] = (
    "summary",
    "status",
    "priority",
    "assignee",
    "reporter",
    "updated",
    "description",
    "comment",
    "issuetype",
    "project",
)
ISSUE_DETAIL_FIELDS: Tuple[str, ...] = (
    "summary",
    "status",
    "priority",
    "assignee",
    "reporter",
    "labels",
    "created",
    "updated",
    "description",
    "comment",
    "issuetype",
    "project",
)
ALLOWED_UPDATE_FIELDS = frozenset({"summary", "description", "labels", "priority", "assignee"})

ISSUE_KEY_RE = re.compile(r"\A[A-Z][A-Z0-9_]{0,30}-[0-9]{1,10}\Z")
PROJECT_KEY_RE = re.compile(r"\A[A-Z][A-Z0-9_]{0,30}\Z")
_URL_QUERY_RE = re.compile(r"([A-Za-z][A-Za-z0-9+.-]*://[^\s'\"<>?#]*)\?[^\s'\"<>#]+", re.IGNORECASE)
_URL_USERINFO_RE = re.compile(r"([A-Za-z][A-Za-z0-9+.-]*://)[^/\s'\"<>@#]+@", re.IGNORECASE)
_TZ_COMPACT_RE = re.compile(r"([+-]\d{2})(\d{2})\Z")
_SAFE_LINK_SCHEME_RE = re.compile(r"\A(?:https?://|mailto:)", re.IGNORECASE)

STATE_KV_KEY = "jira:poll_state:v1"
# Keep persisted state strictly below 32 KiB (well under YCP's 64 KiB kv/set cap).
MAX_STATE_BYTES = 28 * 1024
MAX_TRACKED_ISSUES = 300
MAX_HTTP_RESPONSE_BYTES = 8 * 1024 * 1024
MAX_DESCRIPTION_EVENT_CHARS = 1500
MAX_COMMENT_EVENT_CHARS = 4000
MAX_LOOKBACK_MINUTES = 60 * 24 * 30  # 30 days

_OPENER_CACHE: "OrderedDict[Tuple[str, int], urllib.request.OpenerDirector]" = OrderedDict()
_OPENER_CACHE_LOCK = threading.Lock()
_MAX_OPENER_CACHE_ENTRIES = 16


# ---------- Redaction, SSL & Validation Helpers ----------


def redact_urls_in_text(text: str) -> str:
    """Redact embedded userinfo and query strings from URLs before logging or returning error strings."""
    return _URL_USERINFO_RE.sub(r"\1<redacted>@", _URL_QUERY_RE.sub(r"\1?<redacted>", text))


def _is_loopback_host(host: str) -> bool:
    h = host.strip().lower().strip("[]")
    if h == "localhost":
        return True
    try:
        return ipaddress.ip_address(h).is_loopback
    except ValueError:
        return False


def validate_base_url(raw_url: Any) -> str:
    """Validate and normalize Jira baseUrl.

    - Requires https:// for all non-loopback hosts (loopback allows http:// for local testing/proxy).
    - Supports self-hosted sub-paths (e.g. https://jira.corp.local/jira).
    - Rejects embedded credentials, params, query, fragment, and path traversal segments.
    """
    if not isinstance(raw_url, str) or not raw_url.strip():
        raise ValueError("Jira baseUrl is required")
    raw = raw_url.strip()
    if any(ch in raw for ch in ("\r", "\n", "\x00")):
        raise ValueError("Jira baseUrl contains invalid control characters")
    safe_raw = redact_urls_in_text(raw)
    parsed = urllib.parse.urlparse(raw)
    scheme = (parsed.scheme or "").lower()
    host = parsed.hostname or ""
    if not host:
        raise ValueError(f"Jira baseUrl must include a valid hostname, got {safe_raw!r}")
    if scheme not in ("https", "http"):
        raise ValueError(f"Jira baseUrl must use https:// (or http:// for loopback), got {safe_raw!r}")
    if scheme == "http" and not _is_loopback_host(host):
        raise ValueError(f"Jira baseUrl must use https:// for non-loopback host {host!r}")
    if "@" in parsed.netloc or parsed.username or parsed.password or parsed.params or parsed.query or parsed.fragment:
        raise ValueError("Jira baseUrl must not include credentials, params, query, or fragment")
    # Trigger port validation when explicitly set.
    _ = parsed.port
    # Disallow path traversal (including percent-encoded dot segments) or malformed double slashes in sub-path.
    if parsed.path:
        segments = parsed.path.split("/")
        if any(urllib.parse.unquote(seg) in ("..", ".") for seg in segments):
            raise ValueError(f"Jira baseUrl path must not contain dot segments: {parsed.path!r}")
        if "//" in parsed.path:
            raise ValueError(f"Jira baseUrl path must not contain empty segments: {parsed.path!r}")
    normalized_path = parsed.path.rstrip("/")
    return urllib.parse.urlunparse((scheme, parsed.netloc, normalized_path, "", "", ""))


def validate_issue_key(value: Any, field_name: str = "issueKey") -> str:
    """Strictly validate a Jira issue key (e.g. PROJ-123) before URL interpolation."""
    if not isinstance(value, str) or not ISSUE_KEY_RE.fullmatch(value):
        raise ValueError(f"Invalid Jira {field_name}: {value!r}")
    return value


def extract_issue_key(raw: Any, field_name: str = "issueKey") -> str:
    """Extract and validate a Jira issue key from either 'PROJ-123' or 'jira:PROJ-123'."""
    if not isinstance(raw, str):
        raise ValueError(f"Missing or invalid Jira {field_name}")
    candidate = raw.strip()
    if candidate.startswith("jira:"):
        candidate = candidate[len("jira:"):].strip()
    return validate_issue_key(candidate, field_name=field_name)


def validate_project_key(value: Any, field_name: str = "projectKey") -> str:
    """Strictly validate a single Jira project key (e.g. PROJ) before URL interpolation."""
    if not isinstance(value, str) or not PROJECT_KEY_RE.fullmatch(value.strip()):
        raise ValueError(
            f"Invalid Jira {field_name} {value!r}; expected uppercase key matching ^[A-Z][A-Z0-9_]{{0,30}}$"
        )
    return value.strip()


def parse_enabled_tools(raw: Any, field_name: str = "externalMcpEnabledTools") -> List[str]:
    """Parse an optional comma-separated tool allowlist into deduplicated tool names."""
    if raw is None:
        return []
    if isinstance(raw, (list, tuple)):
        tokens: List[str] = []
        for elem in raw:
            if not isinstance(elem, str):
                raise ValueError(f"{field_name} elements must be strings")
            if any(ord(ch) < 32 or ord(ch) == 127 for ch in elem):
                raise ValueError(f"{field_name} contains forbidden control characters")
            part = elem.strip()
            if part:
                tokens.append(part)
    elif isinstance(raw, str):
        if any(ord(ch) < 32 or ord(ch) == 127 for ch in raw):
            raise ValueError(f"{field_name} contains forbidden control characters")
        tokens = [part.strip() for part in raw.split(",") if part.strip()]
    else:
        raise ValueError(f"{field_name} must be a comma-separated string")

    seen: Set[str] = set()
    out: List[str] = []
    for tok in tokens:
        if tok not in seen:
            seen.add(tok)
            out.append(tok)
    return out


def parse_project_keys(raw: Any) -> List[str]:
    """Parse and strictly validate comma-separated Jira project keys."""
    if raw is None:
        return []
    if isinstance(raw, list):
        tokens = [str(item).strip() for item in raw]
    elif isinstance(raw, str):
        text = raw.strip()
        if not text:
            return []
        tokens = [part.strip() for part in text.split(",")]
    else:
        raise ValueError("projects must be a comma-separated string of Jira project keys")

    seen: Set[str] = set()
    result: List[str] = []
    for tok in tokens:
        if not tok or not PROJECT_KEY_RE.fullmatch(tok):
            raise ValueError(
                f"Invalid Jira project key {tok!r}; expected uppercase keys matching ^[A-Z][A-Z0-9_]{{0,30}}$"
            )
        if tok not in seen:
            seen.add(tok)
            result.append(tok)
    return result


def parse_bool_cfg(value: Any, default: bool) -> bool:
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        low = value.strip().lower()
        if low in ("1", "true", "yes", "on"):
            return True
        if low in ("0", "false", "no", "off"):
            return False
    return default


def parse_clamped_int(value: Any, default: int, minimum: int, maximum: int) -> int:
    if value is None or isinstance(value, bool):
        return default
    try:
        parsed = int(str(value).strip())
    except (TypeError, ValueError):
        return default
    return max(minimum, min(maximum, parsed))


def parse_jira_timestamp_ms(raw: Any) -> int:
    """Parse Jira ISO-8601 timestamps (including +0000 and trailing Z on Python 3.10+) into epoch ms."""
    if not isinstance(raw, str) or not raw.strip():
        return 0
    s = raw.strip()
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    else:
        s = _TZ_COMPACT_RE.sub(r"\1:\2", s)
    try:
        dt = datetime.fromisoformat(s)
    except ValueError:
        return 0
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return int(dt.timestamp() * 1000)


def parse_retry_after_sec(header_val: Optional[str]) -> Optional[int]:
    """Parse HTTP Retry-After header (delta-seconds or HTTP-date) into positive integer seconds."""
    if not header_val:
        return None
    raw = str(header_val).strip()
    if not raw:
        return None
    try:
        return max(1, int(math.ceil(float(raw))))
    except ValueError:
        pass
    try:
        dt = email.utils.parsedate_to_datetime(raw)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        delta = int(math.ceil(dt.timestamp() - time.time()))
        return max(1, delta)
    except Exception:
        return None


def map_jira_priority(priority_name: str) -> Tuple[str, str]:
    """Map Jira priority label to (ycp_routing_priority, meta_severity)."""
    norm = (priority_name or "").strip().lower()
    if norm in ("highest", "blocker", "critical", "urgent", "p0", "sev0", "sev1"):
        return "high", "high"
    if norm in ("high", "major", "p1", "p2", "sev2"):
        return "high", "high"
    if norm in ("low", "minor", "lowest", "trivial", "p4", "p5"):
        return "low", "low"
    return "normal", "normal"


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disallow all 3xx HTTP redirects so Basic Auth and PAT credentials are never leaked."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    def http_error_302(self, req: Any, fp: Any, code: int, msg: str, headers: Any) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def _build_ssl_context(ca_bundle_path: str = "") -> ssl.SSLContext:
    """Create a verified TLS context supporting optional custom CA bundle and macOS CA fallback."""
    ca_path = ca_bundle_path.strip()
    if ca_path:
        if not os.path.isfile(ca_path):
            raise ValueError(f"Configured caBundlePath does not exist or is not a file: {ca_path!r}")
        return ssl.create_default_context(cafile=ca_path)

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


def _get_opener(ca_bundle_path: str = "") -> urllib.request.OpenerDirector:
    path = ca_bundle_path.strip()
    mtime_ns = 0
    if path:
        if not os.path.isfile(path):
            raise ValueError(f"Configured caBundlePath does not exist or is not a file: {path!r}")
        mtime_ns = os.stat(path).st_mtime_ns
    cache_key = (path, mtime_ns)
    with _OPENER_CACHE_LOCK:
        cached = _OPENER_CACHE.get(cache_key)
        if cached is not None:
            _OPENER_CACHE.move_to_end(cache_key)
            return cached
    ctx = _build_ssl_context(path)
    opener = urllib.request.build_opener(
        NoRedirectHandler,
        urllib.request.HTTPSHandler(context=ctx),
    )
    with _OPENER_CACHE_LOCK:
        existing = _OPENER_CACHE.get(cache_key)
        if existing is not None:
            _OPENER_CACHE.move_to_end(cache_key)
            return existing
        _OPENER_CACHE[cache_key] = opener
        while len(_OPENER_CACHE) > _MAX_OPENER_CACHE_ENTRIES:
            _OPENER_CACHE.popitem(last=False)
        return opener


# ---------- JQL Utilities ----------


def split_jql_order_by(jql: str) -> Tuple[str, str]:
    """Safely split a JQL query into (filter_clause, order_by_clause), ignoring quoted strings."""
    text = (jql or "").strip()
    if not text:
        return "", ""
    in_quote: Optional[str] = None
    escaped = False
    n = len(text)
    i = 0
    while i < n:
        ch = text[i]
        if escaped:
            escaped = False
            i += 1
            continue
        if in_quote is not None:
            if ch == "\\":
                escaped = True
            elif ch == in_quote:
                in_quote = None
            i += 1
            continue
        if ch in ('"', "'"):
            in_quote = ch
            i += 1
            continue
        # Match word-boundary `ORDER BY` outside quotes.
        if (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")) and text[i : i + 5].upper() == "ORDER":
            m = re.match(r"ORDER\s+BY\b", text[i:], re.IGNORECASE)
            if m:
                return text[:i].strip(), text[i:].strip()
        i += 1
    return text, ""


def build_effective_jql(
    base_jql: str,
    *,
    projects: Optional[List[str]] = None,
    updated_lookback_minutes: Optional[int] = None,
    order_by_override: Optional[str] = None,
) -> str:
    """Compose project filter, user JQL filter, optional incremental window, and ORDER BY safely."""
    raw = (base_jql or "").strip() or DEFAULT_JQL
    filter_part, order_part = split_jql_order_by(raw)
    clauses: List[str] = []
    if projects:
        validated = parse_project_keys(projects)
        if validated:
            clauses.append(f"project IN ({', '.join(validated)})")
    if filter_part:
        clauses.append(f"({filter_part})")
    if updated_lookback_minutes is not None:
        mins = max(1, min(MAX_LOOKBACK_MINUTES, int(updated_lookback_minutes)))
        clauses.append(f'updated >= "-{mins}m"')
    combined = " AND ".join(clauses)
    override_clean = (order_by_override or "").strip()
    effective_order = override_clean or order_part or "ORDER BY updated DESC"
    if combined:
        return f"{combined} {effective_order}".strip()
    return effective_order


# ---------- Bidirectional ADF (Atlassian Document Format) Helpers ----------


def _apply_adf_marks(text: str, marks: Any) -> str:
    if not text or not isinstance(marks, list):
        return text
    has_code = False
    has_strong = False
    has_em = False
    has_strike = False
    link_href: Optional[str] = None
    for mark in marks:
        if not isinstance(mark, dict):
            continue
        mtype = str(mark.get("type") or "")
        if mtype == "code":
            has_code = True
        elif mtype == "strong":
            has_strong = True
        elif mtype == "em":
            has_em = True
        elif mtype == "strike":
            has_strike = True
        elif mtype == "link":
            attrs = mark.get("attrs")
            if isinstance(attrs, dict) and isinstance(attrs.get("href"), str) and attrs["href"].strip():
                link_href = attrs["href"].strip()

    out = text
    if has_code:
        if "`" in out:
            out = f"`` {out} ``"
        else:
            out = f"`{out}`"
    else:
        if has_strong:
            out = f"**{out}**"
        if has_em:
            out = f"*{out}*"
        if has_strike:
            out = f"~~{out}~~"
    if link_href:
        out = f"[{out}]({link_href})"
    return out


def _render_adf_inline(nodes: Any) -> str:
    if not isinstance(nodes, list):
        return ""
    parts: List[str] = []
    for node in nodes:
        if not isinstance(node, dict):
            continue
        ntype = str(node.get("type") or "")
        attrs = node.get("attrs") if isinstance(node.get("attrs"), dict) else {}
        if ntype == "text":
            parts.append(_apply_adf_marks(str(node.get("text") or ""), node.get("marks")))
        elif ntype == "hardBreak":
            parts.append("\n")
        elif ntype == "mention":
            label = str(attrs.get("text") or attrs.get("id") or "").strip()
            if label:
                parts.append(label if label.startswith("@") else f"@{label}")
        elif ntype == "inlineCard":
            url = str(attrs.get("url") or "").strip()
            if url:
                parts.append(url)
        elif ntype == "emoji":
            emo = str(attrs.get("text") or attrs.get("shortName") or "").strip()
            if emo:
                parts.append(emo)
        elif ntype == "status":
            st = str(attrs.get("text") or "").strip()
            if st:
                parts.append(f"[{st}]")
        elif ntype == "date":
            ts = str(attrs.get("timestamp") or "").strip()
            if ts:
                try:
                    ms = int(ts)
                    sec = ms / 1000.0 if abs(ms) > 10**11 else float(ms)
                    parts.append(datetime.fromtimestamp(sec, tz=timezone.utc).strftime("%Y-%m-%d"))
                except Exception:
                    parts.append(ts)
        elif isinstance(node.get("content"), list):
            parts.append(_render_adf_inline(node["content"]))
    return "".join(parts)


def _render_adf_list(node: Dict[str, Any], ordered: bool, indent: int = 0) -> str:
    items = node.get("content")
    if not isinstance(items, list):
        return ""
    attrs = node.get("attrs") if isinstance(node.get("attrs"), dict) else {}
    try:
        start_num = int(attrs.get("order") or 1)
    except (TypeError, ValueError):
        start_num = 1
    prefix_pad = "  " * indent
    lines: List[str] = []
    for idx, item in enumerate(items):
        if not isinstance(item, dict):
            continue
        marker = f"{start_num + idx}. " if ordered else "- "
        children = item.get("content") if isinstance(item.get("content"), list) else []
        sub_blocks: List[str] = []
        for child in children:
            if not isinstance(child, dict):
                continue
            ctype = str(child.get("type") or "")
            if ctype == "bulletList":
                nested = _render_adf_list(child, ordered=False, indent=indent + 1)
                if nested:
                    sub_blocks.append(nested)
            elif ctype == "orderedList":
                nested = _render_adf_list(child, ordered=True, indent=indent + 1)
                if nested:
                    sub_blocks.append(nested)
            else:
                rendered = _render_adf_block(child, indent=indent + 1)
                if rendered:
                    sub_blocks.append(rendered)
        if not sub_blocks:
            lines.append(f"{prefix_pad}{marker}".rstrip())
            continue
        first_lines = sub_blocks[0].splitlines() or [""]
        lines.append(f"{prefix_pad}{marker}{first_lines[0]}")
        cont_pad = prefix_pad + (" " * len(marker))
        for extra_line in first_lines[1:]:
            lines.append(f"{cont_pad}{extra_line}")
        for extra_block in sub_blocks[1:]:
            if extra_block.startswith("  " * (indent + 1)):
                lines.append(extra_block)
            else:
                for b_line in extra_block.splitlines():
                    lines.append(f"{cont_pad}{b_line}")
    return "\n".join(lines)


def _render_adf_table(node: Dict[str, Any]) -> str:
    rows_raw = node.get("content")
    if not isinstance(rows_raw, list):
        return ""
    rows: List[Tuple[bool, List[str]]] = []
    max_cols = 0
    for row in rows_raw:
        if not isinstance(row, dict) or row.get("type") != "tableRow":
            continue
        cells_raw = row.get("content")
        if not isinstance(cells_raw, list):
            continue
        is_header = False
        cells: List[str] = []
        for cell in cells_raw:
            if not isinstance(cell, dict):
                continue
            if cell.get("type") == "tableHeader":
                is_header = True
            cell_blocks = cell.get("content") if isinstance(cell.get("content"), list) else []
            cell_parts = [_render_adf_block(b) for b in cell_blocks if isinstance(b, dict)]
            cell_text = " ".join(p.strip() for p in cell_parts if p.strip())
            cell_text = cell_text.replace("\n", " ").replace("|", r"\|")
            cells.append(cell_text)
        if cells:
            max_cols = max(max_cols, len(cells))
            rows.append((is_header, cells))
    if not rows or max_cols == 0:
        return ""

    md_lines: List[str] = []
    for r_idx, (is_header, cells) in enumerate(rows):
        padded = cells + [""] * (max_cols - len(cells))
        md_lines.append("| " + " | ".join(padded) + " |")
        if r_idx == 0 and (is_header or len(rows) > 1):
            md_lines.append("| " + " | ".join(["---"] * max_cols) + " |")
    return "\n".join(md_lines)


def _render_adf_block(node: Dict[str, Any], indent: int = 0) -> str:
    ntype = str(node.get("type") or "")
    attrs = node.get("attrs") if isinstance(node.get("attrs"), dict) else {}
    children = node.get("content") if isinstance(node.get("content"), list) else []

    if ntype == "doc":
        blocks = [_render_adf_block(c, indent=indent) for c in children if isinstance(c, dict)]
        return "\n\n".join(b for b in blocks if b)

    if ntype == "paragraph":
        return _render_adf_inline(children)

    if ntype == "heading":
        try:
            level = max(1, min(6, int(attrs.get("level") or 1)))
        except (TypeError, ValueError):
            level = 1
        title = _render_adf_inline(children).strip()
        return f"{'#' * level} {title}" if title else ""

    if ntype == "bulletList":
        return _render_adf_list(node, ordered=False, indent=indent)

    if ntype == "orderedList":
        return _render_adf_list(node, ordered=True, indent=indent)

    if ntype == "taskList":
        lines: List[str] = []
        for item in children:
            if not isinstance(item, dict):
                continue
            iattrs = item.get("attrs") if isinstance(item.get("attrs"), dict) else {}
            checked = str(iattrs.get("state") or "").upper() == "DONE"
            txt = _render_adf_inline(item.get("content") or []).strip()
            lines.append(f"- [{'x' if checked else ' '}] {txt}".rstrip())
        return "\n".join(lines)

    if ntype == "codeBlock":
        lang = str(attrs.get("language") or "").strip()
        raw_parts: List[str] = []
        for child in children:
            if isinstance(child, dict) and child.get("type") == "text":
                raw_parts.append(str(child.get("text") or ""))
            elif isinstance(child, dict) and child.get("type") == "hardBreak":
                raw_parts.append("\n")
        code = "".join(raw_parts).rstrip("\n")
        return f"```{lang}\n{code}\n```" if code else f"```{lang}\n```"

    if ntype == "blockquote":
        inner_blocks = [_render_adf_block(c, indent=indent) for c in children if isinstance(c, dict)]
        inner = "\n\n".join(b for b in inner_blocks if b)
        if not inner:
            return ""
        return "\n".join(f"> {line}" if line else ">" for line in inner.splitlines())

    if ntype == "panel":
        ptype = str(attrs.get("panelType") or "info").upper()
        inner_blocks = [_render_adf_block(c, indent=indent) for c in children if isinstance(c, dict)]
        inner = "\n\n".join(b for b in inner_blocks if b)
        return f"[{ptype}] {inner}".strip() if inner else ""

    if ntype == "rule":
        return "---"

    if ntype == "table":
        return _render_adf_table(node)

    if ntype in ("mediaSingle", "mediaGroup"):
        refs: List[str] = []
        for child in children:
            if isinstance(child, dict) and child.get("type") == "media":
                mattrs = child.get("attrs") if isinstance(child.get("attrs"), dict) else {}
                label = str(mattrs.get("alt") or mattrs.get("url") or mattrs.get("id") or "media")
                refs.append(f"[attachment: {label}]")
        return " ".join(refs)

    if children:
        blocks = [_render_adf_block(c, indent=indent) for c in children if isinstance(c, dict)]
        non_empty = [b for b in blocks if b]
        if non_empty:
            return "\n\n".join(non_empty)
        return _render_adf_inline(children)

    return _render_adf_inline([node])


def adf_to_text(doc: Any) -> str:
    """Convert Atlassian Document Format (ADF) JSON to readable Markdown/plain text.

    Gracefully returns plain strings unchanged (for Jira Server/DC v2 or raw text fallbacks).
    """
    if doc is None:
        return ""
    if isinstance(doc, str):
        return doc
    if isinstance(doc, dict):
        return _render_adf_block(doc).strip()
    if isinstance(doc, list):
        parts = [adf_to_text(item) for item in doc]
        return "\n\n".join(p for p in parts if p).strip()
    return str(doc)


_INLINE_TOKEN_RE = re.compile(
    r"`([^`\n]+)`"
    r"|\[([^\]\n]+)\]\(([^)\s]+)\)"
    r"|\*\*([^\n*]+(?:\*(?!\*)[^\n*]*)*)\*\*"
    r"|~~([^\n~]+)~~"
    r"|\*([^*\n]+)\*"
)


def _parse_inline_to_adf(line: str) -> List[Dict[str, Any]]:
    """Parse lightweight Markdown inline formatting into valid non-empty ADF text nodes."""
    nodes: List[Dict[str, Any]] = []
    pos = 0
    for match in _INLINE_TOKEN_RE.finditer(line):
        if match.start() > pos:
            plain = line[pos : match.start()]
            if plain:
                nodes.append({"type": "text", "text": plain})
        code_txt, link_label, link_href, bold_txt, strike_txt, em_txt = match.groups()
        if code_txt is not None:
            if code_txt:
                nodes.append({"type": "text", "text": code_txt, "marks": [{"type": "code"}]})
        elif link_label is not None and link_href is not None:
            if _SAFE_LINK_SCHEME_RE.match(link_href):
                nodes.append(
                    {
                        "type": "text",
                        "text": link_label,
                        "marks": [{"type": "link", "attrs": {"href": link_href}}],
                    }
                )
            else:
                nodes.append({"type": "text", "text": match.group(0)})
        elif bold_txt is not None:
            if bold_txt:
                nodes.append({"type": "text", "text": bold_txt, "marks": [{"type": "strong"}]})
        elif strike_txt is not None:
            if strike_txt:
                nodes.append({"type": "text", "text": strike_txt, "marks": [{"type": "strike"}]})
        elif em_txt is not None:
            if em_txt:
                nodes.append({"type": "text", "text": em_txt, "marks": [{"type": "em"}]})
        pos = match.end()

    if pos < len(line):
        tail = line[pos:]
        if tail:
            nodes.append({"type": "text", "text": tail})
    return nodes


def _lines_to_paragraph_node(lines: List[str]) -> Dict[str, Any]:
    content: List[Dict[str, Any]] = []
    for idx, line in enumerate(lines):
        if idx > 0:
            content.append({"type": "hardBreak"})
        content.extend(_parse_inline_to_adf(line))
    return {"type": "paragraph", "content": content}


_HEADING_LINE_RE = re.compile(r"\A(#{1,6})\s+(.*)\Z")
_FENCE_OPEN_RE = re.compile(r"\A```([A-Za-z0-9_+-]*)\s*\Z")
_BULLET_LINE_RE = re.compile(r"\A[-*+]\s+(.*)\Z")
_ORDERED_LINE_RE = re.compile(r"\A(\d+)\.\s+(.*)\Z")
_RULE_LINE_RE = re.compile(r"\A(?:---+|\*\*\*+|___+)\s*\Z")
_TABLE_SEP_RE = re.compile(r"\A\|?(?:\s*:?-{3,}:?\s*\|)+\s*:?-{3,}:?\s*\|?\Z")


def _split_md_table_row(line: str) -> List[str]:
    stripped = line.strip()
    if stripped.startswith("|"):
        stripped = stripped[1:]
    if stripped.endswith("|") and not stripped.endswith(r"\|"):
        stripped = stripped[:-1]
    cells: List[str] = []
    buf: List[str] = []
    escaped = False
    for ch in stripped:
        if escaped:
            buf.append(ch)
            escaped = False
            continue
        if ch == "\\":
            escaped = True
            continue
        if ch == "|":
            cells.append("".join(buf).strip())
            buf = []
        else:
            buf.append(ch)
    if escaped:
        buf.append("\\")
    cells.append("".join(buf).strip())
    return cells


def text_to_adf(text: str) -> Dict[str, Any]:
    """Convert plain text / Markdown into valid Atlassian Document Format (ADF) v1 JSON."""
    raw = str(text or "").replace("\r\n", "\n").replace("\r", "\n")
    lines = raw.split("\n")
    blocks: List[Dict[str, Any]] = []
    i = 0
    n = len(lines)

    while i < n:
        line = lines[i]
        stripped = line.strip()

        if not stripped:
            i += 1
            continue

        # Fenced code block
        fence = _FENCE_OPEN_RE.match(stripped)
        if fence:
            lang = fence.group(1).strip()
            code_lines: List[str] = []
            i += 1
            while i < n and lines[i].strip() != "```":
                code_lines.append(lines[i])
                i += 1
            if i < n and lines[i].strip() == "```":
                i += 1
            code_text = "\n".join(code_lines)
            cb_node: Dict[str, Any] = {"type": "codeBlock"}
            if lang:
                cb_node["attrs"] = {"language": lang}
            cb_node["content"] = [{"type": "text", "text": code_text}] if code_text else []
            blocks.append(cb_node)
            continue

        # Horizontal rule
        if _RULE_LINE_RE.match(stripped):
            blocks.append({"type": "rule"})
            i += 1
            continue

        # Heading
        hm = _HEADING_LINE_RE.match(stripped)
        if hm:
            level = len(hm.group(1))
            heading_content = _parse_inline_to_adf(hm.group(2).strip())
            blocks.append({"type": "heading", "attrs": {"level": level}, "content": heading_content})
            i += 1
            continue

        # Markdown table (header row + separator row)
        if "|" in stripped and i + 1 < n and _TABLE_SEP_RE.match(lines[i + 1].strip()):
            header_cells = _split_md_table_row(stripped)
            i += 2
            body_rows: List[List[str]] = []
            while i < n and lines[i].strip() and "|" in lines[i]:
                body_rows.append(_split_md_table_row(lines[i]))
                i += 1
            max_cols = max([len(header_cells)] + [len(r) for r in body_rows])
            adf_rows: List[Dict[str, Any]] = []
            padded_hdr = header_cells + [""] * (max_cols - len(header_cells))
            adf_rows.append(
                {
                    "type": "tableRow",
                    "content": [
                        {
                            "type": "tableHeader",
                            "content": [{"type": "paragraph", "content": _parse_inline_to_adf(cell)}],
                        }
                        for cell in padded_hdr
                    ],
                }
            )
            for row in body_rows:
                padded = row + [""] * (max_cols - len(row))
                adf_rows.append(
                    {
                        "type": "tableRow",
                        "content": [
                            {
                                "type": "tableCell",
                                "content": [{"type": "paragraph", "content": _parse_inline_to_adf(cell)}],
                            }
                            for cell in padded
                        ],
                    }
                )
            blocks.append({"type": "table", "content": adf_rows})
            continue

        # Blockquote
        if stripped.startswith(">"):
            quote_lines: List[str] = []
            while i < n and lines[i].strip().startswith(">"):
                q = lines[i].strip()[1:]
                if q.startswith(" "):
                    q = q[1:]
                quote_lines.append(q)
                i += 1
            blocks.append({"type": "blockquote", "content": [_lines_to_paragraph_node(quote_lines)]})
            continue

        # Bullet list
        if _BULLET_LINE_RE.match(stripped):
            list_items: List[Dict[str, Any]] = []
            while i < n:
                bm = _BULLET_LINE_RE.match(lines[i].strip())
                if not bm:
                    break
                list_items.append(
                    {
                        "type": "listItem",
                        "content": [{"type": "paragraph", "content": _parse_inline_to_adf(bm.group(1))}],
                    }
                )
                i += 1
            blocks.append({"type": "bulletList", "content": list_items})
            continue

        # Ordered list
        om = _ORDERED_LINE_RE.match(stripped)
        if om:
            order_start = int(om.group(1))
            list_items = []
            while i < n:
                om2 = _ORDERED_LINE_RE.match(lines[i].strip())
                if not om2:
                    break
                list_items.append(
                    {
                        "type": "listItem",
                        "content": [{"type": "paragraph", "content": _parse_inline_to_adf(om2.group(2))}],
                    }
                )
                i += 1
            ol_node: Dict[str, Any] = {"type": "orderedList", "content": list_items}
            if order_start != 1:
                ol_node["attrs"] = {"order": order_start}
            blocks.append(ol_node)
            continue

        # Normal paragraph (accumulate lines until blank line or block start)
        para_lines: List[str] = []
        while i < n:
            cur = lines[i]
            cur_s = cur.strip()
            if not cur_s:
                break
            if para_lines and (
                _FENCE_OPEN_RE.match(cur_s)
                or _HEADING_LINE_RE.match(cur_s)
                or _RULE_LINE_RE.match(cur_s)
                or cur_s.startswith(">")
                or _BULLET_LINE_RE.match(cur_s)
                or _ORDERED_LINE_RE.match(cur_s)
                or ("|" in cur_s and i + 1 < n and _TABLE_SEP_RE.match(lines[i + 1].strip()))
            ):
                break
            para_lines.append(cur)
            i += 1
        blocks.append(_lines_to_paragraph_node(para_lines))

    if not blocks:
        blocks = [{"type": "paragraph", "content": []}]
    return {"type": "doc", "version": 1, "content": blocks}


# ---------- Configuration & Jira REST Client ----------


@dataclass
class JiraConfig:
    base_url: str
    auth_mode: str
    api_token: str
    email: str = ""
    projects: List[str] = field(default_factory=list)
    jql: str = DEFAULT_JQL
    watch_comments: bool = True
    poll_interval_sec: int = DEFAULT_POLL_INTERVAL_SEC
    max_issues_per_poll: int = DEFAULT_MAX_ISSUES_PER_POLL
    ca_bundle_path: str = ""
    mcp_mode: str = MCP_MODE_BUILTIN
    external_mcp_command: str = ""
    external_mcp_args: str = ""
    external_mcp_enabled_tools: str = ""

    @property
    def api_version(self) -> str:
        return "3" if self.auth_mode == AUTH_MODE_CLOUD_BASIC else "2"

    @property
    def is_cloud(self) -> bool:
        return self.auth_mode == AUTH_MODE_CLOUD_BASIC

    @classmethod
    def from_dict(cls, cfg: Optional[Dict[str, Any]] = None) -> "JiraConfig":
        raw = cfg if isinstance(cfg, dict) else {}

        def _get_str(key: str, env_key: str, default: str = "") -> str:
            val = raw.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
            env_val = os.environ.get(env_key, "")
            return env_val.strip() if env_val.strip() else default

        base_url = validate_base_url(_get_str("baseUrl", "JIRA_BASE_URL"))
        auth_mode = _get_str("authMode", "JIRA_AUTH_MODE", AUTH_MODE_CLOUD_BASIC).lower()
        if auth_mode not in VALID_AUTH_MODES:
            raise ValueError(
                f"Invalid authMode {auth_mode!r}; expected one of: {', '.join(sorted(VALID_AUTH_MODES))}"
            )
        api_token = _get_str("apiToken", "JIRA_API_TOKEN")
        if not api_token:
            raise ValueError("Jira apiToken is required")
        if any(ch in api_token for ch in ("\r", "\n")):
            raise ValueError("Jira apiToken contains invalid newline characters")

        email_val = _get_str("email", "JIRA_EMAIL")
        if auth_mode == AUTH_MODE_CLOUD_BASIC:
            if not email_val:
                raise ValueError("Account email is required when authMode is 'cloud_basic'")
            if any(ch in email_val for ch in ("\r", "\n", ":")):
                raise ValueError("Account email contains invalid characters")

        raw_projects = raw.get("projects")
        if raw_projects is None or (isinstance(raw_projects, str) and not raw_projects.strip()):
            raw_projects = os.environ.get("JIRA_PROJECTS", "")
        projects = parse_project_keys(raw_projects)

        jql = _get_str("jql", "JIRA_JQL", DEFAULT_JQL) or DEFAULT_JQL
        raw_watch = raw.get("watchComments")
        if raw_watch is None:
            raw_watch = os.environ.get("JIRA_WATCH_COMMENTS")
        watch_comments = parse_bool_cfg(raw_watch, True)

        raw_poll = raw.get("pollIntervalSec")
        if raw_poll is None:
            raw_poll = os.environ.get("JIRA_POLL_INTERVAL_SEC")
        poll_interval_sec = parse_clamped_int(
            raw_poll, DEFAULT_POLL_INTERVAL_SEC, MIN_POLL_INTERVAL_SEC, MAX_POLL_INTERVAL_SEC
        )

        raw_max = raw.get("maxIssuesPerPoll")
        if raw_max is None:
            raw_max = os.environ.get("JIRA_MAX_ISSUES_PER_POLL")
        max_issues_per_poll = parse_clamped_int(
            raw_max, DEFAULT_MAX_ISSUES_PER_POLL, MIN_MAX_ISSUES_PER_POLL, MAX_MAX_ISSUES_PER_POLL
        )

        ca_bundle_path = _get_str("caBundlePath", "JIRA_CA_BUNDLE_PATH")
        if ca_bundle_path:
            ca_bundle_path = os.path.expanduser(ca_bundle_path)
            if not os.path.isfile(ca_bundle_path):
                raise ValueError(f"Configured caBundlePath does not exist or is not a file: {ca_bundle_path!r}")

        raw_mcp_mode = raw.get("mcpMode")
        if raw_mcp_mode is not None and not isinstance(raw_mcp_mode, str):
            raise ValueError("mcpMode must be a string")
        mcp_mode = _get_str("mcpMode", "JIRA_MCP_MODE", MCP_MODE_BUILTIN).lower()
        if mcp_mode not in VALID_MCP_MODES:
            raise ValueError(
                f"Invalid mcpMode {mcp_mode!r}; expected one of: {', '.join(sorted(VALID_MCP_MODES))}"
            )

        raw_ext_cmd = raw.get("externalMcpCommand")
        if raw_ext_cmd is None:
            raw_ext_cmd = os.environ.get("JIRA_EXTERNAL_MCP_COMMAND", "")
        external_mcp_command = validate_cli_command(raw_ext_cmd, "externalMcpCommand")

        raw_ext_args = raw.get("externalMcpArgs")
        if raw_ext_args is None:
            raw_ext_args = os.environ.get("JIRA_EXTERNAL_MCP_ARGS", "")
        parsed_ext_args = parse_cli_args(raw_ext_args, "externalMcpArgs")
        if isinstance(raw_ext_args, (list, tuple)):
            external_mcp_args = json.dumps(parsed_ext_args, ensure_ascii=False) if parsed_ext_args else ""
        elif isinstance(raw_ext_args, str):
            external_mcp_args = raw_ext_args.strip()
        else:
            external_mcp_args = ""

        raw_ext_tools = raw.get("externalMcpEnabledTools")
        if raw_ext_tools is None:
            raw_ext_tools = os.environ.get("JIRA_EXTERNAL_MCP_ENABLED_TOOLS", "")
        enabled_tools = parse_enabled_tools(raw_ext_tools, "externalMcpEnabledTools")
        external_mcp_enabled_tools = ",".join(enabled_tools)

        return cls(
            base_url=base_url,
            auth_mode=auth_mode,
            api_token=api_token,
            email=email_val,
            projects=projects,
            jql=jql,
            watch_comments=watch_comments,
            poll_interval_sec=poll_interval_sec,
            max_issues_per_poll=max_issues_per_poll,
            ca_bundle_path=ca_bundle_path,
            mcp_mode=mcp_mode,
            external_mcp_command=external_mcp_command,
            external_mcp_args=external_mcp_args,
            external_mcp_enabled_tools=external_mcp_enabled_tools,
        )


def _is_uvx_command(cmd: str) -> bool:
    return os.path.basename(cmd.replace("\\", "/")).lower() in _UVX_BASENAMES


def build_jira_bridge_spec(
    cfg: JiraConfig,
) -> Tuple[BridgeRuntimeConfig, Callable[[], Optional[StdioMcpUpstream]]]:
    """Build the BridgeRuntimeConfig and lazy StdioMcpUpstream factory for Jira MCP federation."""
    if cfg.mcp_mode != MCP_MODE_EXTERNAL:
        return (
            BridgeRuntimeConfig(
                mode=MCP_MODE_BUILTIN,
                upstream_server_name=EXTERNAL_MCP_SERVER_NAME,
                upstream_description="",
            ),
            lambda: None,
        )

    cmd = validate_cli_command(cfg.external_mcp_command, "externalMcpCommand") or DEFAULT_EXTERNAL_MCP_COMMAND
    is_uvx = _is_uvx_command(cmd)

    if cfg.external_mcp_args:
        args = parse_cli_args(cfg.external_mcp_args, "externalMcpArgs")
    elif not cfg.external_mcp_command or is_uvx:
        args = ["--python", sys.executable, DEFAULT_EXTERNAL_MCP_PACKAGE]
    else:
        args = []

    extra_env: Dict[str, str] = {"JIRA_URL": cfg.base_url}
    if is_uvx:
        extra_env["UV_PYTHON_PREFERENCE"] = "only-system"

    if cfg.auth_mode == AUTH_MODE_SERVER_PAT:
        extra_env["JIRA_PERSONAL_TOKEN"] = cfg.api_token
    else:
        extra_env["JIRA_USERNAME"] = cfg.email
        extra_env["JIRA_API_TOKEN"] = cfg.api_token

    enabled_list = parse_enabled_tools(cfg.external_mcp_enabled_tools, "externalMcpEnabledTools")
    allow_tools: Optional[List[str]] = enabled_list if enabled_list else None
    if enabled_list:
        extra_env["ENABLED_TOOLS"] = ",".join(enabled_list)

    # Custom CA bundle rule: disable OS truststore override only when a custom CA file is configured.
    if cfg.ca_bundle_path:
        extra_env["MCP_ATLASSIAN_USE_SYSTEM_TRUSTSTORE"] = "false"
        extra_env["JIRA_SSL_VERIFY"] = "true"

    # Never inject CONFLUENCE_* variables so mcp-atlassian exposes Jira tools only.
    sub_env = build_sanitized_subprocess_env(
        extra_env,
        ca_bundle_path=cfg.ca_bundle_path,
        include_node_ca=False,
    )
    runtime_cfg = BridgeRuntimeConfig(
        mode=MCP_MODE_EXTERNAL,
        upstream_server_name=EXTERNAL_MCP_SERVER_NAME,
        upstream_description=EXTERNAL_MCP_DESCRIPTION,
        route_path="/mcp/upstream",
        allow_tools=allow_tools,
    )
    secrets = [cfg.api_token] if cfg.api_token else []

    def _factory() -> StdioMcpUpstream:
        return StdioMcpUpstream(
            cmd,
            args,
            env=sub_env,
            client_name="yi-console-jira",
            client_version=conn.version,
            secrets_to_scrub=secrets,
        )

    return runtime_cfg, _factory


def _format_jira_error_body(status_code: int, body: str) -> str:
    text = (body or "").strip()
    if text:
        try:
            obj = json.loads(text)
            if isinstance(obj, dict):
                parts: List[str] = []
                msgs = obj.get("errorMessages")
                if isinstance(msgs, list):
                    parts.extend(str(m).strip() for m in msgs if str(m).strip())
                errs = obj.get("errors")
                if isinstance(errs, dict):
                    for k, v in errs.items():
                        parts.append(f"{k}: {v}")
                if not parts and obj.get("message"):
                    parts.append(str(obj["message"]).strip())
                if parts:
                    return redact_urls_in_text("; ".join(parts))[:400]
        except Exception:
            pass
    return redact_urls_in_text(text)[:300] or f"HTTP {status_code}"


class JiraHttpError(RuntimeError):
    def __init__(self, status_code: int, body: str, retry_after_sec: Optional[int] = None) -> None:
        self.status_code = int(status_code)
        self.body = body
        self.retry_after_sec = retry_after_sec
        detail = _format_jira_error_body(self.status_code, body)
        super().__init__(f"Jira HTTP {self.status_code}: {detail}")


def _extract_user_id(user: Any) -> str:
    if not isinstance(user, dict):
        return ""
    for field_name in ("accountId", "name", "key", "emailAddress"):
        val = user.get(field_name)
        if isinstance(val, str) and val.strip():
            return val.strip()
    return ""


def _extract_user_name(user: Any) -> str:
    if not isinstance(user, dict):
        return ""
    for field_name in ("displayName", "name", "emailAddress", "accountId"):
        val = user.get(field_name)
        if isinstance(val, str) and val.strip():
            return val.strip()
    return ""


class JiraClient:
    """Async/sync REST client supporting both Jira Cloud v3 and Jira Server/DC v2."""

    def __init__(
        self,
        config: Optional[JiraConfig] = None,
        config_provider: Optional[Callable[[], Dict[str, Any]]] = None,
    ) -> None:
        self._static_config = config
        self._config_provider = config_provider or (lambda: conn.config)
        self.self_ids: Set[str] = set()
        self.self_ids_lower: Set[str] = set()
        self.self_display_name: str = ""

    def get_config(self) -> JiraConfig:
        if self._static_config is not None:
            return self._static_config
        return JiraConfig.from_dict(self._config_provider())

    def _auth_header(self, cfg: JiraConfig) -> str:
        if cfg.auth_mode == AUTH_MODE_CLOUD_BASIC:
            creds = base64.b64encode(f"{cfg.email}:{cfg.api_token}".encode("utf-8")).decode("ascii")
            return f"Basic {creds}"
        return f"Bearer {cfg.api_token}"

    def _http_sync(
        self,
        cfg: JiraConfig,
        method: str,
        api_path: str,
        body: Optional[Dict[str, Any]] = None,
        *,
        timeout: float = 20.0,
    ) -> Any:
        url = f"{cfg.base_url}{api_path}"
        data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
        headers = {
            "Authorization": self._auth_header(cfg),
            "Accept": "application/json",
            "User-Agent": "yi-console-jira-connector/1.0.0",
        }
        if data is not None:
            headers["Content-Type"] = "application/json; charset=utf-8"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        opener = _get_opener(cfg.ca_bundle_path)
        try:
            with opener.open(req, timeout=timeout) as resp:
                status = getattr(resp, "status", 200)
                cl_hdr = resp.headers.get("Content-Length")
                if cl_hdr is not None:
                    try:
                        if int(cl_hdr.strip()) > MAX_HTTP_RESPONSE_BYTES:
                            raise ValueError(f"Jira response Content-Length exceeds {MAX_HTTP_RESPONSE_BYTES} bytes")
                    except ValueError as exc:
                        if "exceeds" in str(exc):
                            raise
                chunks: List[bytes] = []
                total = 0
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > MAX_HTTP_RESPONSE_BYTES:
                        raise ValueError(f"Jira response exceeds {MAX_HTTP_RESPONSE_BYTES} bytes")
                    chunks.append(chunk)
                raw = b"".join(chunks)
                if status == 204 or not raw.strip():
                    return {}
                return json.loads(raw.decode("utf-8"))
        except urllib.error.HTTPError as exc:
            try:
                err_body = ""
                try:
                    if exc.fp is not None:
                        err_body = exc.read(8192).decode("utf-8", errors="replace")
                except Exception:
                    err_body = ""
                if not err_body.strip():
                    err_body = str(exc.reason or "")
                retry_after = parse_retry_after_sec(exc.headers.get("Retry-After") if exc.headers else None)
                raise JiraHttpError(exc.code, err_body, retry_after_sec=retry_after) from exc
            finally:
                with contextlib.suppress(Exception):
                    exc.close()

    async def api(
        self,
        method: str,
        endpoint: str,
        body: Optional[Dict[str, Any]] = None,
        *,
        timeout: float = 20.0,
    ) -> Any:
        cfg = self.get_config()
        suffix = endpoint if endpoint.startswith("/") else f"/{endpoint}"
        api_path = f"/rest/api/{cfg.api_version}{suffix}"
        return await asyncio.to_thread(self._http_sync, cfg, method, api_path, body, timeout=timeout)

    def _record_identity(self, myself: Any) -> Dict[str, Any]:
        if not isinstance(myself, dict):
            return {}
        ids: Set[str] = set()
        for key in ("accountId", "name", "key"):
            val = myself.get(key)
            if isinstance(val, str) and val.strip():
                ids.add(val.strip())
        self.self_ids = ids
        self.self_ids_lower = {i.lower() for i in ids}
        self.self_display_name = _extract_user_name(myself)
        return myself

    def is_self_id(self, user_id: str) -> bool:
        if not user_id:
            return False
        return user_id in self.self_ids or user_id.lower() in self.self_ids_lower

    def is_self_author(self, author: Any) -> bool:
        if not isinstance(author, dict) or not self.self_ids:
            return False
        for key in ("accountId", "name", "key"):
            val = author.get(key)
            if isinstance(val, str) and val.strip():
                v = val.strip()
                if key == "accountId":
                    if v in self.self_ids:
                        return True
                elif v in self.self_ids or v.lower() in self.self_ids_lower:
                    return True
        return False

    async def get_myself(self, *, timeout: float = 15.0) -> Dict[str, Any]:
        res = await self.api("GET", "/myself", timeout=timeout)
        if not isinstance(res, dict):
            raise RuntimeError("Unexpected non-object response from Jira /myself")
        return self._record_identity(res)

    async def search_issues(
        self,
        jql: str,
        *,
        max_issues: int = DEFAULT_MAX_ISSUES_PER_POLL,
        fields: Optional[List[str]] = None,
        skip_issue: Optional[Callable[[Dict[str, Any]], bool]] = None,
    ) -> List[Dict[str, Any]]:
        """Execute a paginated JQL search using the correct endpoint for Cloud v3 vs Server v2.

        - Jira Cloud (`cloud_basic`): strictly `POST /rest/api/3/search/jql` with `nextPageToken`.
        - Jira Server/DC (`server_pat`): `POST /rest/api/2/search` with `startAt`.
        """
        cfg = self.get_config()
        limit = max(1, min(MAX_MAX_ISSUES_PER_POLL, int(max_issues)))
        req_fields = list(fields) if fields is not None else list(SEARCH_FIELDS)
        collected: List[Dict[str, Any]] = []
        max_scanned = max(limit * 5, 500)
        scanned = 0

        if cfg.is_cloud:
            next_token: Optional[str] = None
            seen_tokens: Set[str] = set()
            while len(collected) < limit and scanned < max_scanned:
                remaining = limit - len(collected)
                payload: Dict[str, Any] = {
                    "jql": jql,
                    "maxResults": remaining,
                    "fields": req_fields,
                }
                if next_token:
                    payload["nextPageToken"] = next_token
                res = await self.api("POST", "/search/jql", payload)
                if not isinstance(res, dict):
                    break
                batch = res.get("issues")
                if not isinstance(batch, list) or not batch:
                    break
                for item in batch:
                    scanned += 1
                    if isinstance(item, dict):
                        if skip_issue is not None and skip_issue(item):
                            continue
                        collected.append(item)
                        if len(collected) >= limit:
                            break
                is_last = res.get("isLast")
                raw_next = res.get("nextPageToken")
                token_str = str(raw_next).strip() if isinstance(raw_next, str) and raw_next.strip() else None
                if is_last is True or not token_str or token_str in seen_tokens:
                    break
                seen_tokens.add(token_str)
                next_token = token_str
            return collected

        # Jira Server / Data Center v2
        start_at = 0
        while len(collected) < limit and scanned < max_scanned:
            remaining = limit - len(collected)
            payload = {
                "jql": jql,
                "startAt": start_at,
                "maxResults": remaining,
                "fields": req_fields,
            }
            res = await self.api("POST", "/search", payload)
            if not isinstance(res, dict):
                break
            batch = res.get("issues")
            if not isinstance(batch, list) or not batch:
                break
            for item in batch:
                scanned += 1
                if isinstance(item, dict):
                    if skip_issue is not None and skip_issue(item):
                        continue
                    collected.append(item)
                    if len(collected) >= limit:
                        break
            start_at += len(batch)
            total = res.get("total")
            if isinstance(total, int) and start_at >= total:
                break
            if total is None and len(batch) < remaining:
                break
        return collected

    async def get_issue(self, issue_key: str, *, fields: Optional[List[str]] = None) -> Dict[str, Any]:
        safe_key = extract_issue_key(issue_key)
        f_list = fields if fields is not None else list(ISSUE_DETAIL_FIELDS)
        qs = urllib.parse.urlencode({"fields": ",".join(f_list)})
        res = await self.api("GET", f"/issue/{urllib.parse.quote(safe_key, safe='')}?{qs}")
        if not isinstance(res, dict):
            raise RuntimeError(f"Unexpected non-object response fetching issue {safe_key}")
        return res

    async def get_comments(
        self,
        issue_key: str,
        *,
        start_at: int = 0,
        max_results: int = 20,
    ) -> Dict[str, Any]:
        safe_key = extract_issue_key(issue_key)
        qs = urllib.parse.urlencode(
            {"startAt": max(0, int(start_at)), "maxResults": max(1, min(100, int(max_results)))}
        )
        res = await self.api("GET", f"/issue/{urllib.parse.quote(safe_key, safe='')}/comment?{qs}")
        return res if isinstance(res, dict) else {"comments": [], "total": 0, "startAt": start_at}

    async def add_comment(self, issue_key: str, text: str) -> Dict[str, Any]:
        safe_key = extract_issue_key(issue_key)
        cfg = self.get_config()
        body_payload: Any = text_to_adf(text) if cfg.is_cloud else str(text)
        res = await self.api(
            "POST",
            f"/issue/{urllib.parse.quote(safe_key, safe='')}/comment",
            {"body": body_payload},
        )
        return res if isinstance(res, dict) else {}

    async def get_transitions(self, issue_key: str) -> List[Dict[str, Any]]:
        safe_key = extract_issue_key(issue_key)
        res = await self.api("GET", f"/issue/{urllib.parse.quote(safe_key, safe='')}/transitions")
        raw = res.get("transitions") if isinstance(res, dict) else []
        return [t for t in raw if isinstance(t, dict)] if isinstance(raw, list) else []

    async def transition_issue(self, issue_key: str, transition_id: str) -> None:
        safe_key = extract_issue_key(issue_key)
        tid = str(transition_id or "").strip()
        if not tid:
            raise ValueError("transition_id must be a non-empty string")
        await self.api(
            "POST",
            f"/issue/{urllib.parse.quote(safe_key, safe='')}/transitions",
            {"transition": {"id": tid}},
        )

    async def update_issue(self, issue_key: str, fields: Dict[str, Any]) -> None:
        safe_key = extract_issue_key(issue_key)
        await self.api(
            "PUT",
            f"/issue/{urllib.parse.quote(safe_key, safe='')}",
            {"fields": fields},
        )

    async def get_project(self, project_key: str) -> Dict[str, Any]:
        safe_key = validate_project_key(project_key)
        res = await self.api("GET", f"/project/{urllib.parse.quote(safe_key, safe='')}")
        if not isinstance(res, dict):
            raise RuntimeError(f"Unexpected non-object response fetching project {safe_key}")
        return res

    async def list_projects(self, *, query: str = "", limit: int = 30) -> List[Dict[str, Any]]:
        cfg = self.get_config()
        lim = max(1, min(50, int(limit)))
        q = str(query or "").strip()
        raw_items: List[Dict[str, Any]] = []
        if cfg.is_cloud:
            params: Dict[str, Any] = {"maxResults": lim}
            if q:
                params["query"] = q
            qs = urllib.parse.urlencode(params)
            res = await self.api("GET", f"/project/search?{qs}")
            vals = res.get("values") if isinstance(res, dict) else []
            if isinstance(vals, list):
                raw_items = [p for p in vals if isinstance(p, dict)][:lim]
        else:
            res = await self.api("GET", "/project")
            all_items = [p for p in res if isinstance(p, dict)] if isinstance(res, list) else []
            if q:
                q_low = q.lower()
                all_items = [
                    p
                    for p in all_items
                    if q_low in str(p.get("key") or "").lower() or q_low in str(p.get("name") or "").lower()
                ]
            raw_items = all_items[:lim]

        out: List[Dict[str, Any]] = []
        for p in raw_items:
            key = str(p.get("key") or "").strip()
            out.append(
                {
                    "key": key,
                    "id": str(p.get("id") or ""),
                    "name": str(p.get("name") or ""),
                    "projectTypeKey": str(p.get("projectTypeKey") or ""),
                    "url": f"{cfg.base_url}/browse/{urllib.parse.quote(key, safe='')}" if key else None,
                }
            )
        return out

    async def search_users(self, query: str, *, limit: int = 20) -> List[Dict[str, Any]]:
        q = str(query or "").strip()
        if not q:
            raise ValueError("query must be a non-empty string")
        cfg = self.get_config()
        lim = max(1, min(50, int(limit)))
        param_key = "query" if cfg.is_cloud else "username"
        qs = urllib.parse.urlencode({param_key: q, "maxResults": lim})
        res = await self.api("GET", f"/user/search?{qs}")
        raw_users = [u for u in res if isinstance(u, dict)][:lim] if isinstance(res, list) else []

        out: List[Dict[str, Any]] = []
        for u in raw_users:
            if cfg.is_cloud:
                entry: Dict[str, Any] = {
                    "accountId": str(u.get("accountId") or ""),
                    "displayName": str(u.get("displayName") or ""),
                    "active": bool(u.get("active", True)),
                }
            else:
                entry = {
                    "name": str(u.get("name") or ""),
                    "key": str(u.get("key") or ""),
                    "displayName": str(u.get("displayName") or ""),
                    "active": bool(u.get("active", True)),
                }
            email_addr = str(u.get("emailAddress") or "").strip()
            if email_addr:
                entry["emailAddress"] = email_addr
            out.append(entry)
        return out

    async def create_issue(self, fields: Dict[str, Any]) -> Dict[str, Any]:
        res = await self.api("POST", "/issue", {"fields": fields})
        if not isinstance(res, dict):
            raise RuntimeError("Unexpected non-object response from Jira create issue")
        return res

    def browse_url(self, issue_key: str) -> str:
        safe_key = extract_issue_key(issue_key)
        cfg = self.get_config()
        return f"{cfg.base_url}/browse/{safe_key}"


jira = JiraClient()


# ---------- Bounded LRU Polling State (strictly < 32 KiB) ----------


class JiraPollState:
    """Bounded LRU snapshot store persisted in YCP KV well under the 64 KiB kv/set limit."""

    def __init__(
        self,
        *,
        initialized: bool = False,
        last_updated_ms: int = 0,
        issues: Optional[OrderedDict[str, Dict[str, str]]] = None,
        seed_new_issues_once: bool = False,
        max_bytes: int = MAX_STATE_BYTES,
        max_issues: int = MAX_TRACKED_ISSUES,
    ) -> None:
        self.initialized = bool(initialized)
        self.last_updated_ms = max(0, int(last_updated_ms))
        self.issues: OrderedDict[str, Dict[str, str]] = issues if issues is not None else OrderedDict()
        self.seed_new_issues_once = bool(seed_new_issues_once)
        self.max_bytes = max(512, int(max_bytes))
        self.max_issues = max(1, int(max_issues))

    @staticmethod
    def _compact_snapshot(status: str, assignee: str, last_comment_id: str, updated: str) -> Dict[str, str]:
        return {
            "status": str(status or "")[:64],
            "assignee": str(assignee or "")[:64],
            "last_comment_id": str(last_comment_id or "")[:64],
            "updated": str(updated or "")[:40],
        }

    def get_issue(self, issue_key: str) -> Optional[Dict[str, str]]:
        return self.issues.get(issue_key)

    def put_issue(
        self,
        issue_key: str,
        *,
        status: str,
        assignee: str,
        last_comment_id: str,
        updated: str,
    ) -> None:
        self.issues[issue_key] = self._compact_snapshot(status, assignee, last_comment_id, updated)
        self.issues.move_to_end(issue_key)
        while len(self.issues) > self.max_issues:
            self.issues.popitem(last=False)

    def trim_to_budget(self) -> str:
        """Trim least-recently-used issue snapshots until serialized UTF-8 payload <= max_bytes."""
        while len(self.issues) > self.max_issues:
            self.issues.popitem(last=False)

        def _dump() -> str:
            payload: Dict[str, Any] = {
                "v": 1,
                "initialized": self.initialized,
                "last_updated_ms": self.last_updated_ms,
                "issues": self.issues,
            }
            if self.seed_new_issues_once:
                payload["seed_new_issues_once"] = True
            return json.dumps(
                payload,
                ensure_ascii=False,
                separators=(",", ":"),
            )

        encoded_str = _dump()
        cur_bytes = len(encoded_str.encode("utf-8"))
        while cur_bytes > self.max_bytes and self.issues:
            excess = cur_bytes - self.max_bytes
            # Estimate per-entry UTF-8 size dynamically and drop conservatively so multi-byte entries never wipe the cache.
            if excess > 1024 and len(self.issues) > 1:
                avg_bytes = max(1, cur_bytes // len(self.issues))
                drop_count = max(1, min(len(self.issues) - 1, (excess // avg_bytes) // 2))
            else:
                drop_count = 1
            for _ in range(drop_count):
                if self.issues:
                    self.issues.popitem(last=False)
            encoded_str = _dump()
            cur_bytes = len(encoded_str.encode("utf-8"))
        return encoded_str

    @classmethod
    def from_json(
        cls,
        raw: Optional[str],
        *,
        max_bytes: int = MAX_STATE_BYTES,
        max_issues: int = MAX_TRACKED_ISSUES,
    ) -> "JiraPollState":
        if not raw or not isinstance(raw, str):
            return cls(max_bytes=max_bytes, max_issues=max_issues)
        try:
            data = json.loads(raw)
        except Exception:
            return cls(max_bytes=max_bytes, max_issues=max_issues)
        if not isinstance(data, dict):
            return cls(max_bytes=max_bytes, max_issues=max_issues)

        issues_od: OrderedDict[str, Dict[str, str]] = OrderedDict()
        raw_issues = data.get("issues")
        if isinstance(raw_issues, dict):
            for k, v in raw_issues.items():
                if not isinstance(k, str) or not ISSUE_KEY_RE.fullmatch(k) or not isinstance(v, dict):
                    continue
                issues_od[k] = cls._compact_snapshot(
                    str(v.get("status") or ""),
                    str(v.get("assignee") or ""),
                    str(v.get("last_comment_id") or ""),
                    str(v.get("updated") or ""),
                )
        raw_last_ms = data.get("last_updated_ms")
        if isinstance(raw_last_ms, bool) or raw_last_ms is None:
            last_updated_ms = 0
        else:
            try:
                last_updated_ms = int(raw_last_ms)
            except (TypeError, ValueError):
                last_updated_ms = 0
        state = cls(
            initialized=bool(data.get("initialized")),
            last_updated_ms=last_updated_ms,
            issues=issues_od,
            seed_new_issues_once=bool(data.get("seed_new_issues_once")),
            max_bytes=max_bytes,
            max_issues=max_issues,
        )
        state.trim_to_budget()
        return state


# ---------- Runtime Watch Rules & Incremental Poller ----------


@dataclass
class WatchRules:
    projects: List[str] = field(default_factory=list)
    jql: str = DEFAULT_JQL
    watch_comments: bool = True
    source: str = "config"  # "config" | "kv_override"


def _watch_scope_expanded(
    old_projects: List[str],
    old_jql: str,
    new_projects: List[str],
    new_jql: str,
) -> bool:
    """Return True if changing watch rules could expose previously untracked historical issues."""
    if new_jql != old_jql:
        return True
    if new_projects == old_projects:
        return False
    # Empty project list means unfiltered (all projects).
    if not new_projects and bool(old_projects):
        return True
    if not old_projects and bool(new_projects):
        return False
    return bool(set(new_projects) - set(old_projects))


def _parse_persisted_watch_rules(raw: Optional[str]) -> Optional[Dict[str, Any]]:
    if not raw or not isinstance(raw, str):
        return None
    try:
        data = json.loads(raw)
    except Exception:
        return None
    if not isinstance(data, dict):
        return None
    override: Dict[str, Any] = {}
    if "projects" in data and data["projects"] is not None:
        try:
            projs = parse_project_keys(data["projects"])
            override["projects"] = projs[:MAX_WATCH_PROJECTS]
        except ValueError:
            return None
    if "jql" in data and isinstance(data["jql"], str):
        jql_str = data["jql"].strip()
        if jql_str:
            override["jql"] = jql_str
    if "watchComments" in data and isinstance(data["watchComments"], bool):
        override["watchComments"] = data["watchComments"]
    return override if override else None


def _extract_comments_from_fields(fields: Dict[str, Any]) -> Tuple[List[Dict[str, Any]], int]:
    raw_c = fields.get("comment")
    if isinstance(raw_c, dict):
        items = raw_c.get("comments")
        comments = [c for c in items if isinstance(c, dict)] if isinstance(items, list) else []
        total_raw = raw_c.get("total")
        total = int(total_raw) if isinstance(total_raw, int) else len(comments)
        return comments, total
    if isinstance(raw_c, list):
        comments = [c for c in raw_c if isinstance(c, dict)]
        return comments, len(comments)
    return [], 0


def _find_new_comments(
    comments: List[Dict[str, Any]],
    last_comment_id: str,
    prev_updated_str: str,
) -> List[Dict[str, Any]]:
    if not comments:
        return []
    if not last_comment_id:
        return list(comments)
    for idx, c in enumerate(comments):
        if str(c.get("id") or "") == last_comment_id:
            return comments[idx + 1 :]
    if last_comment_id.isdigit():
        last_num = int(last_comment_id)
        numeric_newer = [c for c in comments if str(c.get("id") or "").isdigit() and int(str(c["id"])) > last_num]
        if numeric_newer or all(str(c.get("id") or "").isdigit() for c in comments):
            return numeric_newer
    prev_ms = parse_jira_timestamp_ms(prev_updated_str)
    return [c for c in comments if parse_jira_timestamp_ms(c.get("created") or c.get("updated")) > prev_ms]


def _format_issue_summary_text(
    issue_key: str,
    summary: str,
    issue_type: str,
    status: str,
    priority: str,
    assignee_name: str,
    description_text: str,
) -> str:
    meta_parts: List[str] = []
    if issue_type:
        meta_parts.append(f"Type: {issue_type}")
    if status:
        meta_parts.append(f"Status: {status}")
    if priority:
        meta_parts.append(f"Priority: {priority}")
    if assignee_name:
        meta_parts.append(f"Assignee: {assignee_name}")
    lines = [f"[{issue_key}] {summary}".strip()]
    if meta_parts:
        lines.append(" | ".join(meta_parts))
    desc = description_text.strip()
    if desc:
        if len(desc) > MAX_DESCRIPTION_EVENT_CHARS:
            desc = desc[:MAX_DESCRIPTION_EVENT_CHARS].rstrip() + "..."
        lines.append("")
        lines.append(desc)
    return "\n".join(lines)


class JiraPoller:
    """Manages startup baseline sync, dynamic watch rules, incremental JQL polling, and KV state."""

    def __init__(self, connector: YcpConnector, client: JiraClient) -> None:
        self._conn = connector
        self._client = client
        self.state = JiraPollState()
        self._state_loaded = False
        self._identity_loaded = False
        self._watch_rules_loaded = False
        self._watch_rules_override: Optional[Dict[str, Any]] = None
        self._seed_generation = 0
        self._state_load_lock: Optional[asyncio.Lock] = None
        self._state_load_lock_loop: Optional[asyncio.AbstractEventLoop] = None
        self._watch_rules_load_lock: Optional[asyncio.Lock] = None
        self._watch_rules_load_lock_loop: Optional[asyncio.AbstractEventLoop] = None

    def _get_state_load_lock(self) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._state_load_lock is None or self._state_load_lock_loop is not loop:
            self._state_load_lock = asyncio.Lock()
            self._state_load_lock_loop = loop
        return self._state_load_lock

    def _get_watch_rules_load_lock(self) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._watch_rules_load_lock is None or self._watch_rules_load_lock_loop is not loop:
            self._watch_rules_load_lock = asyncio.Lock()
            self._watch_rules_load_lock_loop = loop
        return self._watch_rules_load_lock

    def reset_for_tests(self) -> None:
        self.state = JiraPollState()
        self._state_loaded = False
        self._identity_loaded = False
        self._watch_rules_loaded = False
        self._watch_rules_override = None
        self._seed_generation = 0
        self._state_load_lock = None
        self._state_load_lock_loop = None
        self._watch_rules_load_lock = None
        self._watch_rules_load_lock_loop = None

    async def load_state(self, *, force: bool = False) -> None:
        async with self._get_state_load_lock():
            if self._state_loaded and not force:
                return
            raw = await self._conn.kv_get(STATE_KV_KEY)
            self.state = JiraPollState.from_json(raw)
            self._state_loaded = True

    async def save_state(self) -> None:
        payload = self.state.trim_to_budget()
        await self._conn.kv_set(STATE_KV_KEY, payload)

    async def load_watch_rules(self, *, force: bool = False) -> Optional[Dict[str, Any]]:
        async with self._get_watch_rules_load_lock():
            if self._watch_rules_loaded and not force:
                return self._watch_rules_override
            raw = await self._conn.kv_get(KV_WATCH_RULES_KEY)
            self._watch_rules_override = _parse_persisted_watch_rules(raw)
            self._watch_rules_loaded = True
            return self._watch_rules_override

    def get_effective_watch_rules(self, cfg: Optional[JiraConfig] = None) -> WatchRules:
        resolved_cfg = cfg if cfg is not None else self._client.get_config()
        projects = list(resolved_cfg.projects)
        jql = resolved_cfg.jql
        watch_comments = resolved_cfg.watch_comments
        source = "config"
        ov = self._watch_rules_override
        if isinstance(ov, dict):
            source = "kv_override"
            if "projects" in ov:
                projects = list(ov["projects"])
            if "jql" in ov:
                jql = str(ov["jql"] or "").strip() or DEFAULT_JQL
            if "watchComments" in ov:
                watch_comments = bool(ov["watchComments"])
        return WatchRules(
            projects=projects,
            jql=jql,
            watch_comments=watch_comments,
            source=source,
        )

    def arm_seed_new_issues_once(self) -> None:
        self._seed_generation += 1
        self.state.seed_new_issues_once = True

    async def ensure_identity(self) -> None:
        if not self._identity_loaded:
            await self._client.get_myself()
            self._identity_loaded = True

    async def _latest_comments_for_issue(
        self,
        issue_key: str,
        fields: Dict[str, Any],
        *,
        fetch_if_truncated: bool,
    ) -> List[Dict[str, Any]]:
        comments, total = _extract_comments_from_fields(fields)
        if fetch_if_truncated and (total > len(comments) or fields.get("comment") is None):
            start_at = max(0, total - 20) if total > 20 else 0
            fetched = await self._client.get_comments(issue_key, start_at=start_at, max_results=20)
            raw_list = fetched.get("comments")
            if isinstance(raw_list, list):
                comments = [c for c in raw_list if isinstance(c, dict)]
            try:
                fetched_total = int(fetched.get("total") or 0)
            except (TypeError, ValueError):
                fetched_total = 0
            if fetched_total > start_at + len(comments):
                tail_start = max(0, fetched_total - 20)
                fetched_tail = await self._client.get_comments(issue_key, start_at=tail_start, max_results=20)
                tail_list = fetched_tail.get("comments")
                if isinstance(tail_list, list):
                    comments = [c for c in tail_list if isinstance(c, dict)]
        return comments

    async def poll_once(self, *, now_ms: Optional[int] = None) -> int:
        """Run one poll cycle. Returns the number of YCP inbound events emitted."""
        cfg = self._client.get_config()
        if not self._identity_loaded:
            await self.ensure_identity()
        if not self._state_loaded:
            await self.load_state()
        if not self._watch_rules_loaded:
            await self.load_watch_rules()

        rules = self.get_effective_watch_rules(cfg)
        captured_seed_gen = self._seed_generation
        current_ms = int(time.time() * 1000) if now_ms is None else int(now_ms)

        # Baseline sync on first startup: record snapshots without emitting old tickets.
        if not self.state.initialized:
            jql = build_effective_jql(rules.jql, projects=rules.projects, updated_lookback_minutes=None)
            issues = await self._client.search_issues(jql, max_issues=cfg.max_issues_per_poll)
            max_seen_ms = self.state.last_updated_ms
            for issue in reversed(issues):
                raw_key = issue.get("key")
                if not isinstance(raw_key, str) or not ISSUE_KEY_RE.fullmatch(raw_key):
                    continue
                fields = issue.get("fields") if isinstance(issue.get("fields"), dict) else {}
                status_name = str((fields.get("status") or {}).get("name") or "") if isinstance(fields.get("status"), dict) else ""
                assignee_id = _extract_user_id(fields.get("assignee"))
                updated_str = str(fields.get("updated") or "")
                updated_ms = parse_jira_timestamp_ms(updated_str)
                max_seen_ms = max(max_seen_ms, updated_ms)
                comments = await self._latest_comments_for_issue(
                    raw_key, fields, fetch_if_truncated=rules.watch_comments
                )
                last_cid = str(comments[-1].get("id") or "") if comments else ""
                self.state.put_issue(
                    raw_key,
                    status=status_name,
                    assignee=assignee_id,
                    last_comment_id=last_cid,
                    updated=updated_str,
                )
            self.state.last_updated_ms = max_seen_ms or current_ms
            self.state.initialized = True
            if self._seed_generation == captured_seed_gen:
                self.state.seed_new_issues_once = False
            await self.save_state()
            return 0

        # Incremental poll (with optional one-shot seed-only handling for newly added scope).
        seed_only = bool(self.state.seed_new_issues_once)

        if seed_only:
            jql = build_effective_jql(
                rules.jql,
                projects=rules.projects,
                updated_lookback_minutes=None,
            )
            issues = await self._client.search_issues(jql, max_issues=cfg.max_issues_per_poll)
        else:
            if self.state.last_updated_ms > 0 and current_ms >= self.state.last_updated_ms:
                elapsed_min = max(1, int(math.ceil((current_ms - self.state.last_updated_ms) / 60000.0)))
                lookback_min = min(MAX_LOOKBACK_MINUTES, elapsed_min + 2)
            else:
                lookback_min = max(5, int(math.ceil(cfg.poll_interval_sec / 60.0)) + 2)

            jql = build_effective_jql(
                rules.jql,
                projects=rules.projects,
                updated_lookback_minutes=lookback_min,
                order_by_override="ORDER BY updated ASC",
            )

            def _is_unchanged_tracked(item: Dict[str, Any]) -> bool:
                raw_k = item.get("key")
                if not isinstance(raw_k, str) or not ISSUE_KEY_RE.fullmatch(raw_k):
                    return False
                prev_snap = self.state.get_issue(raw_k)
                if prev_snap is None:
                    return False
                flds = item.get("fields") if isinstance(item.get("fields"), dict) else {}
                upd = str(flds.get("updated") or "")
                if not upd or upd != prev_snap.get("updated", ""):
                    return False
                st_obj = flds.get("status") if isinstance(flds.get("status"), dict) else {}
                if str(st_obj.get("name") or "") != prev_snap.get("status", ""):
                    return False
                if _extract_user_id(flds.get("assignee")) != prev_snap.get("assignee", ""):
                    return False
                return True

            issues = await self._client.search_issues(
                jql,
                max_issues=cfg.max_issues_per_poll,
                skip_issue=_is_unchanged_tracked,
            )

        # Process oldest-updated first so events arrive in chronological order.
        ordered_issues = sorted(
            (item for item in issues if isinstance(item, dict)),
            key=lambda it: parse_jira_timestamp_ms(
                (it.get("fields") or {}).get("updated") if isinstance(it.get("fields"), dict) else ""
            ),
        )

        emitted = 0
        state_dirty = False
        had_error = False
        try:
            for issue in ordered_issues:
                raw_key = issue.get("key")
                if not isinstance(raw_key, str) or not ISSUE_KEY_RE.fullmatch(raw_key):
                    continue
                fields = issue.get("fields") if isinstance(issue.get("fields"), dict) else {}
                project_obj = fields.get("project") if isinstance(fields.get("project"), dict) else {}
                project_key = str(project_obj.get("key") or raw_key.split("-", 1)[0])
                project_name = str(project_obj.get("name") or project_key)
                summary = str(fields.get("summary") or "(no summary)").strip()
                status_obj = fields.get("status") if isinstance(fields.get("status"), dict) else {}
                status_name = str(status_obj.get("name") or "")
                issue_type_obj = fields.get("issuetype") if isinstance(fields.get("issuetype"), dict) else {}
                issue_type_name = str(issue_type_obj.get("name") or "")
                priority_obj = fields.get("priority") if isinstance(fields.get("priority"), dict) else {}
                priority_name = str(priority_obj.get("name") or "")
                ycp_priority, severity = map_jira_priority(priority_name)

                assignee_obj = fields.get("assignee") if isinstance(fields.get("assignee"), dict) else None
                assignee_id = _extract_user_id(assignee_obj)
                assignee_name = _extract_user_name(assignee_obj)
                reporter_obj = fields.get("reporter") if isinstance(fields.get("reporter"), dict) else None
                reporter_id = _extract_user_id(reporter_obj)
                reporter_name = _extract_user_name(reporter_obj)

                updated_str = str(fields.get("updated") or "")
                updated_ms = parse_jira_timestamp_ms(updated_str) or current_ms
                issue_url = f"{cfg.base_url}/browse/{raw_key}"
                thread_id = f"jira:{raw_key}"
                prev = self.state.get_issue(raw_key)

                base_meta: Dict[str, Any] = {
                    "issueKey": raw_key,
                    "projectKey": project_key,
                    "status": status_name,
                    "issueType": issue_type_name,
                    "priority": priority_name,
                    "severity": severity,
                    "assignee": assignee_name or assignee_id,
                }

                if prev is None:
                    comments = await self._latest_comments_for_issue(
                        raw_key, fields, fetch_if_truncated=rules.watch_comments
                    )
                    last_cid = str(comments[-1].get("id") or "") if comments else ""
                    if seed_only:
                        # Rule-change incremental seed-only baseline: record newly discovered historical
                        # issues silently without flooding inbound events.
                        self.state.put_issue(
                            raw_key,
                            status=status_name,
                            assignee=assignee_id,
                            last_comment_id=last_cid,
                            updated=updated_str,
                        )
                        self.state.last_updated_ms = max(self.state.last_updated_ms, updated_ms)
                        state_dirty = True
                        continue
                    assigned_to_self = self._client.is_self_id(assignee_id)
                    ev_type = "jira.issue.assigned" if assigned_to_self else "jira.issue.updated"
                    desc_text = adf_to_text(fields.get("description"))
                    text = _format_issue_summary_text(
                        raw_key, summary, issue_type_name, status_name, priority_name, assignee_name, desc_text
                    )
                    sender_id = reporter_id or assignee_id or "jira-system"
                    sender_name = reporter_name or assignee_name or "Jira"
                    sender_role = "user" if (reporter_id or assignee_id) else "system"
                    await self._conn.push_event(
                        event_id=f"jira:{raw_key}:new:{updated_ms}",
                        event_type=ev_type,
                        thread_id=thread_id,
                        channel_id=project_key,
                        channel_type="ticket",
                        channel_name=project_name,
                        is_thread_scoped=True,
                        sender_id=sender_id,
                        sender_name=sender_name,
                        sender_role=sender_role,
                        addressed=assigned_to_self,
                        priority=ycp_priority,
                        text=text,
                        url=issue_url,
                        occurred_at=updated_ms,
                        meta=base_meta,
                    )
                    emitted += 1
                    self.state.put_issue(
                        raw_key,
                        status=status_name,
                        assignee=assignee_id,
                        last_comment_id=last_cid,
                        updated=updated_str,
                    )
                    self.state.last_updated_ms = max(self.state.last_updated_ms, updated_ms)
                    state_dirty = True
                    continue

                # Existing tracked issue: compute targeted deltas (even during a seed-only poll cycle!).
                prev_status = prev.get("status", "")
                prev_assignee = prev.get("assignee", "")
                prev_comment_id = prev.get("last_comment_id", "")
                prev_updated = prev.get("updated", "")

                issue_changed_ts = bool(updated_str and updated_str != prev_updated)
                comments = await self._latest_comments_for_issue(
                    raw_key,
                    fields,
                    fetch_if_truncated=(rules.watch_comments and issue_changed_ts),
                )
                newest_cid = prev_comment_id
                issue_emitted = 0
                saw_suppressed_comment = False

                # 1. Assignee change
                if assignee_id and assignee_id != prev_assignee:
                    assigned_to_self = self._client.is_self_id(assignee_id)
                    meta = dict(base_meta)
                    meta["previousAssignee"] = prev_assignee
                    text = (
                        f"[{raw_key}] {summary}\n"
                        f"Assigned to {assignee_name or assignee_id}"
                        f" (Status: {status_name or 'Unknown'}, Priority: {priority_name or 'Normal'})"
                    )
                    await self._conn.push_event(
                        event_id=f"jira:{raw_key}:assigned:{assignee_id}:{updated_ms}",
                        event_type="jira.issue.assigned",
                        thread_id=thread_id,
                        channel_id=project_key,
                        channel_type="ticket",
                        channel_name=project_name,
                        is_thread_scoped=True,
                        sender_id=reporter_id or assignee_id or "jira-system",
                        sender_name=reporter_name or assignee_name or "Jira",
                        sender_role="user" if (reporter_id or assignee_id) else "system",
                        addressed=assigned_to_self,
                        priority=ycp_priority,
                        text=text,
                        url=issue_url,
                        occurred_at=updated_ms,
                        meta=meta,
                    )
                    issue_emitted += 1
                    emitted += 1

                # 2. Status transition
                if status_name and status_name != prev_status:
                    meta = dict(base_meta)
                    meta["previousStatus"] = prev_status
                    text = (
                        f"[{raw_key}] {summary}\n"
                        f"Status changed: {prev_status or '(none)'} -> {status_name}"
                        f" (Priority: {priority_name or 'Normal'})"
                    )
                    await self._conn.push_event(
                        event_id=f"jira:{raw_key}:status:{prev_status}->{status_name}:{updated_ms}",
                        event_type="jira.issue.status_changed",
                        thread_id=thread_id,
                        channel_id=project_key,
                        channel_type="ticket",
                        channel_name=project_name,
                        is_thread_scoped=True,
                        sender_id=assignee_id or reporter_id or "jira-system",
                        sender_name=assignee_name or reporter_name or "Jira",
                        sender_role="user" if (assignee_id or reporter_id) else "system",
                        addressed=self._client.is_self_id(assignee_id),
                        priority=ycp_priority,
                        text=text,
                        url=issue_url,
                        occurred_at=updated_ms,
                        meta=meta,
                    )
                    issue_emitted += 1
                    emitted += 1

                # 3. New comments (filtered against self-authored comments to prevent loops)
                new_comments = _find_new_comments(comments, prev_comment_id, prev_updated)
                if new_comments:
                    for comment in new_comments:
                        cid = str(comment.get("id") or "").strip()
                        if cid:
                            newest_cid = cid
                        c_author = comment.get("author") if isinstance(comment.get("author"), dict) else None
                        if self._client.is_self_author(c_author):
                            saw_suppressed_comment = True
                            continue
                        if not rules.watch_comments:
                            saw_suppressed_comment = True
                            continue
                        body_text = adf_to_text(comment.get("body")).strip()
                        if len(body_text) > MAX_COMMENT_EVENT_CHARS:
                            body_text = body_text[:MAX_COMMENT_EVENT_CHARS].rstrip() + "..."
                        c_sender_id = _extract_user_id(c_author) or "jira-user"
                        c_sender_name = _extract_user_name(c_author) or "Jira User"
                        c_ts = parse_jira_timestamp_ms(comment.get("created") or comment.get("updated")) or updated_ms
                        mentioned_self = bool(
                            self._client.self_display_name
                            and f"@{self._client.self_display_name}".lower() in body_text.lower()
                        )
                        c_meta = dict(base_meta)
                        c_meta["commentId"] = cid
                        c_url = f"{issue_url}?focusedCommentId={urllib.parse.quote(cid, safe='')}" if cid else issue_url
                        await self._conn.push_event(
                            event_id=f"jira:{raw_key}:comment:{cid or c_ts}",
                            event_type="jira.comment.created",
                            thread_id=thread_id,
                            channel_id=project_key,
                            channel_type="ticket",
                            channel_name=project_name,
                            reply_to_id=cid or None,
                            is_thread_scoped=True,
                            sender_id=c_sender_id,
                            sender_name=c_sender_name,
                            sender_role="user",
                            addressed=(self._client.is_self_id(assignee_id) or mentioned_self),
                            priority=ycp_priority,
                            text=f"[{raw_key}] {summary}\nComment by {c_sender_name}:\n{body_text}",
                            url=c_url,
                            occurred_at=c_ts,
                            meta=c_meta,
                        )
                        issue_emitted += 1
                        emitted += 1

                # 4. General ticket field update (skip if the only activity was a filtered/self comment)
                if issue_changed_ts and issue_emitted == 0 and not saw_suppressed_comment:
                    desc_text = adf_to_text(fields.get("description"))
                    text = _format_issue_summary_text(
                        raw_key, summary, issue_type_name, status_name, priority_name, assignee_name, desc_text
                    )
                    await self._conn.push_event(
                        event_id=f"jira:{raw_key}:updated:{updated_ms}",
                        event_type="jira.issue.updated",
                        thread_id=thread_id,
                        channel_id=project_key,
                        channel_type="ticket",
                        channel_name=project_name,
                        is_thread_scoped=True,
                        sender_id=assignee_id or reporter_id or "jira-system",
                        sender_name=assignee_name or reporter_name or "Jira",
                        sender_role="user" if (assignee_id or reporter_id) else "system",
                        addressed=self._client.is_self_id(assignee_id),
                        priority=ycp_priority,
                        text=text,
                        url=issue_url,
                        occurred_at=updated_ms,
                        meta=base_meta,
                    )
                    emitted += 1

                if (
                    issue_changed_ts
                    or status_name != prev_status
                    or assignee_id != prev_assignee
                    or newest_cid != prev_comment_id
                ):
                    self.state.put_issue(
                        raw_key,
                        status=status_name,
                        assignee=assignee_id,
                        last_comment_id=newest_cid,
                        updated=updated_str,
                    )
                    self.state.last_updated_ms = max(self.state.last_updated_ms, updated_ms)
                    state_dirty = True

            if seed_only and self._seed_generation == captured_seed_gen:
                self.state.seed_new_issues_once = False
                state_dirty = True
        except BaseException:
            had_error = True
            raise
        finally:
            if state_dirty:
                if had_error:
                    with contextlib.suppress(Exception):
                        await self.save_state()
                else:
                    await self.save_state()
        return emitted


poller = JiraPoller(conn, jira)


# ---------- YCP Outbox, Context & MCP Tool Handlers ----------


def _resolve_target_issue_key(target: Dict[str, Any], bmeta: Optional[Dict[str, Any]] = None) -> str:
    raw_thread = target.get("threadId")
    if isinstance(raw_thread, str) and raw_thread.strip():
        return extract_issue_key(raw_thread, field_name="threadId")
    raw_channel = target.get("channelId")
    if isinstance(raw_channel, str) and raw_channel.strip():
        return extract_issue_key(raw_channel, field_name="channelId")
    if isinstance(bmeta, dict):
        raw_meta_key = bmeta.get("issueKey")
        if isinstance(raw_meta_key, str) and raw_meta_key.strip():
            return extract_issue_key(raw_meta_key, field_name="bindingMeta.issueKey")
    raise ValueError("Missing Jira issue key in target.threadId or target.channelId")


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> Optional[str]:
    action = str(env.get("action") or "reply").strip().lower()
    if action not in ("reply", "send", "notify", "confirm"):
        raise OutboxError(
            f"Jira connector does not support outbox action {action!r}",
            disposition="permanent",
        )
    target = env.get("target") if isinstance(env.get("target"), dict) else {}
    payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
    bmeta = env.get("bindingMeta") if isinstance(env.get("bindingMeta"), dict) else {}

    try:
        issue_key = _resolve_target_issue_key(target, bmeta)
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc

    text = str(payload.get("text") or "").strip()
    if not text:
        raise OutboxError("Cannot post an empty comment to Jira", disposition="permanent")

    try:
        res = await jira.add_comment(issue_key, text)
    except json.JSONDecodeError as exc:
        raise OutboxError(
            f"Malformed JSON response from Jira: {redact_urls_in_text(str(exc))}",
            disposition="retryable",
        ) from exc
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc
    except JiraHttpError as exc:
        if exc.status_code == 429:
            raise OutboxError(
                str(exc),
                disposition="retryable",
                retry_after_sec=exc.retry_after_sec or 30,
            ) from exc
        if exc.status_code >= 500:
            raise OutboxError(
                str(exc),
                disposition="retryable",
                retry_after_sec=exc.retry_after_sec,
            ) from exc
        raise OutboxError(str(exc), disposition="permanent") from exc
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        raise OutboxError(
            f"Network error posting Jira comment: {redact_urls_in_text(str(exc))}",
            disposition="retryable",
        ) from exc

    cid = str(res.get("id") or "").strip()
    return cid or None


@conn.on_context
async def handle_context(params: Dict[str, Any]) -> Dict[str, Any]:
    issue_key = _resolve_target_issue_key(
        {"threadId": params.get("threadId"), "channelId": params.get("channelId")},
        params.get("bindingMeta") if isinstance(params.get("bindingMeta"), dict) else None,
    )
    limit = parse_clamped_int(params.get("limit"), 20, 1, 100)
    raw_cursor = params.get("cursor")
    offset: Optional[int] = None
    if raw_cursor is not None and str(raw_cursor).strip() != "":
        try:
            offset = int(str(raw_cursor).strip())
        except ValueError as exc:
            raise ValueError(f"Invalid pagination cursor: {raw_cursor!r}") from exc
        if offset < 0:
            raise ValueError(f"Invalid negative pagination cursor: {offset}")

    cfg = jira.get_config()
    issue_url = f"{cfg.base_url}/browse/{issue_key}"
    messages: List[Dict[str, Any]] = []
    next_cursor: Optional[str] = None

    if offset is None:
        issue = await jira.get_issue(issue_key)
        fields = issue.get("fields") if isinstance(issue.get("fields"), dict) else {}
        summary = str(fields.get("summary") or "(no summary)").strip()
        status_name = str((fields.get("status") or {}).get("name") or "") if isinstance(fields.get("status"), dict) else ""
        priority_name = str((fields.get("priority") or {}).get("name") or "") if isinstance(fields.get("priority"), dict) else ""
        issue_type = str((fields.get("issuetype") or {}).get("name") or "") if isinstance(fields.get("issuetype"), dict) else ""
        assignee_name = _extract_user_name(fields.get("assignee"))
        reporter = fields.get("reporter") if isinstance(fields.get("reporter"), dict) else None
        description_text = adf_to_text(fields.get("description"))

        lead_text = _format_issue_summary_text(
            issue_key, summary, issue_type, status_name, priority_name, assignee_name, description_text
        )
        lead_ts = parse_jira_timestamp_ms(fields.get("created") or fields.get("updated"))
        messages.append(
            {
                "id": f"issue:{issue_key}",
                "sender": {
                    "id": _extract_user_id(reporter) or "jira-system",
                    "name": _extract_user_name(reporter) or "Jira",
                    "role": "user" if reporter else "system",
                },
                "occurredAt": lead_ts,
                "text": lead_text,
                "url": issue_url,
            }
        )

        if limit == 1:
            page = await jira.get_comments(issue_key, start_at=0, max_results=1)
            total = int(page.get("total") or len(page.get("comments") or []))
            if total > 0:
                next_cursor = "0"
            return {"messages": messages, "nextCursor": next_cursor}

        comment_limit = limit - 1
        comment_offset = 0
    else:
        comment_limit = limit
        comment_offset = offset

    page = await jira.get_comments(issue_key, start_at=comment_offset, max_results=comment_limit)
    raw_comments = page.get("comments") if isinstance(page.get("comments"), list) else []
    total_comments = int(page.get("total") or (comment_offset + len(raw_comments)))
    for c in raw_comments:
        if not isinstance(c, dict):
            continue
        cid = str(c.get("id") or "")
        author = c.get("author") if isinstance(c.get("author"), dict) else None
        messages.append(
            {
                "id": cid or f"comment:{comment_offset}",
                "sender": {
                    "id": _extract_user_id(author) or "jira-user",
                    "name": _extract_user_name(author) or "Jira User",
                    "role": "bot" if jira.is_self_author(author) else "user",
                },
                "occurredAt": parse_jira_timestamp_ms(c.get("created") or c.get("updated")),
                "text": adf_to_text(c.get("body")),
                "url": f"{issue_url}?focusedCommentId={urllib.parse.quote(cid, safe='')}" if cid else issue_url,
            }
        )

    fetched_end = comment_offset + len(raw_comments)
    if raw_comments and fetched_end < total_comments:
        next_cursor = str(fetched_end)

    return {"messages": messages, "nextCursor": next_cursor}


def _issue_brief(issue: Dict[str, Any], base_url: str) -> Dict[str, Any]:
    key = str(issue.get("key") or "")
    fields = issue.get("fields") if isinstance(issue.get("fields"), dict) else {}
    project = fields.get("project") if isinstance(fields.get("project"), dict) else {}
    status = fields.get("status") if isinstance(fields.get("status"), dict) else {}
    priority = fields.get("priority") if isinstance(fields.get("priority"), dict) else {}
    issue_type = fields.get("issuetype") if isinstance(fields.get("issuetype"), dict) else {}
    return {
        "key": key,
        "summary": str(fields.get("summary") or ""),
        "status": str(status.get("name") or ""),
        "priority": str(priority.get("name") or ""),
        "issueType": str(issue_type.get("name") or ""),
        "project": str(project.get("key") or ""),
        "assignee": _extract_user_name(fields.get("assignee")) or None,
        "reporter": _extract_user_name(fields.get("reporter")) or None,
        "updated": str(fields.get("updated") or ""),
        "url": f"{base_url}/browse/{key}" if key else None,
    }


@conn.mcp_tool(
    name="jira_search",
    domain="issue",
    description="Search Jira issues using a JQL query (uses POST /rest/api/3/search/jql on Cloud and POST /rest/api/2/search on Server/DC).",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "jql": {"type": "string", "description": "JQL query string (e.g. 'project = PROJ AND status != Done ORDER BY updated DESC')."},
            "maxResults": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20},
        },
        "required": ["jql"],
    },
)
async def tool_jira_search(inp: Dict[str, Any]) -> Dict[str, Any]:
    jql = str(inp.get("jql") or "").strip()
    if not jql:
        raise ValueError("jql must be a non-empty string")
    raw_max = inp.get("maxResults") if inp.get("maxResults") is not None else inp.get("max_results")
    max_results = parse_clamped_int(raw_max, 20, 1, 100)
    cfg = jira.get_config()
    issues = await jira.search_issues(jql, max_issues=max_results)
    return {
        "count": len(issues),
        "issues": [_issue_brief(item, cfg.base_url) for item in issues],
    }


@conn.mcp_tool(
    name="jira_get_issue",
    domain="issue",
    description="Fetch full details of a Jira issue including description (converted from ADF on Cloud) and recent comments.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "issueKey": {"type": "string", "description": "Jira issue key (e.g. PROJ-123)."},
            "commentLimit": {"type": "integer", "minimum": 0, "maximum": 100, "default": 20},
        },
        "required": ["issueKey"],
    },
)
async def tool_jira_get_issue(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_key = inp.get("issueKey") if inp.get("issueKey") is not None else inp.get("issue_key")
    issue_key = extract_issue_key(raw_key)
    raw_cl = inp.get("commentLimit") if inp.get("commentLimit") is not None else inp.get("comment_limit")
    comment_limit = parse_clamped_int(raw_cl, 20, 0, 100)

    cfg = jira.get_config()
    issue = await jira.get_issue(issue_key)
    fields = issue.get("fields") if isinstance(issue.get("fields"), dict) else {}
    project = fields.get("project") if isinstance(fields.get("project"), dict) else {}
    status = fields.get("status") if isinstance(fields.get("status"), dict) else {}
    priority = fields.get("priority") if isinstance(fields.get("priority"), dict) else {}
    issue_type = fields.get("issuetype") if isinstance(fields.get("issuetype"), dict) else {}
    assignee = fields.get("assignee") if isinstance(fields.get("assignee"), dict) else None
    reporter = fields.get("reporter") if isinstance(fields.get("reporter"), dict) else None
    labels = fields.get("labels") if isinstance(fields.get("labels"), list) else []

    comments, total_comments = _extract_comments_from_fields(fields)
    if comment_limit > 0 and total_comments > len(comments):
        start_at = max(0, total_comments - comment_limit)
        fetched = await jira.get_comments(issue_key, start_at=start_at, max_results=comment_limit)
        raw_list = fetched.get("comments")
        if isinstance(raw_list, list):
            comments = [c for c in raw_list if isinstance(c, dict)]
    if comment_limit == 0:
        recent_comments: List[Dict[str, Any]] = []
    else:
        recent_comments = [
            {
                "id": str(c.get("id") or ""),
                "authorId": _extract_user_id(c.get("author")),
                "author": _extract_user_name(c.get("author")),
                "created": str(c.get("created") or ""),
                "body": adf_to_text(c.get("body")),
            }
            for c in comments[-comment_limit:]
        ]

    return {
        "key": issue_key,
        "url": f"{cfg.base_url}/browse/{issue_key}",
        "project": str(project.get("key") or issue_key.split("-", 1)[0]),
        "issueType": str(issue_type.get("name") or ""),
        "summary": str(fields.get("summary") or ""),
        "status": str(status.get("name") or ""),
        "priority": str(priority.get("name") or ""),
        "labels": [str(lbl) for lbl in labels],
        "assignee": (
            {"id": _extract_user_id(assignee), "name": _extract_user_name(assignee)} if assignee else None
        ),
        "reporter": (
            {"id": _extract_user_id(reporter), "name": _extract_user_name(reporter)} if reporter else None
        ),
        "created": str(fields.get("created") or ""),
        "updated": str(fields.get("updated") or ""),
        "description": adf_to_text(fields.get("description")),
        "commentCount": total_comments,
        "comments": recent_comments,
    }


@conn.mcp_tool(
    name="jira_get_transitions",
    domain="issue",
    description="List available workflow transitions for a Jira issue.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "issueKey": {"type": "string", "description": "Jira issue key (e.g. PROJ-123)."},
        },
        "required": ["issueKey"],
    },
)
async def tool_jira_get_transitions(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_key = inp.get("issueKey") if inp.get("issueKey") is not None else inp.get("issue_key")
    issue_key = extract_issue_key(raw_key)
    transitions = await jira.get_transitions(issue_key)
    return {
        "issueKey": issue_key,
        "transitions": [
            {
                "id": str(t.get("id") or ""),
                "name": str(t.get("name") or ""),
                "toStatus": str((t.get("to") or {}).get("name") or "") if isinstance(t.get("to"), dict) else "",
            }
            for t in transitions
        ],
    }


@conn.mcp_tool(
    name="jira_add_comment",
    domain="comment",
    description="Add a comment to a Jira issue (converted to ADF automatically on Jira Cloud).",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "issueKey": {"type": "string", "description": "Jira issue key (e.g. PROJ-123)."},
            "body": {"type": "string", "description": "Comment text (plain text or Markdown)."},
        },
        "required": ["issueKey", "body"],
    },
)
async def tool_jira_add_comment(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_key = inp.get("issueKey") if inp.get("issueKey") is not None else inp.get("issue_key")
    issue_key = extract_issue_key(raw_key)
    body = str(inp.get("body") or "").strip()
    if not body:
        raise ValueError("Comment body must be a non-empty string")
    res = await jira.add_comment(issue_key, body)
    cid = str(res.get("id") or "")
    url = jira.browse_url(issue_key)
    if cid:
        url = f"{url}?focusedCommentId={urllib.parse.quote(cid, safe='')}"
    return {"ok": True, "issueKey": issue_key, "commentId": cid, "url": url}


@conn.mcp_tool(
    name="jira_transition_issue",
    domain="issue",
    description="Transition a Jira issue by transition_id or transition name, with an optional comment.",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "issueKey": {"type": "string", "description": "Jira issue key (e.g. PROJ-123)."},
            "transition_id": {"type": "string", "description": "Transition ID from jira_get_transitions."},
            "name": {"type": "string", "description": "Case-insensitive transition name or target status name."},
            "comment": {"type": "string", "description": "Optional comment to post alongside the transition."},
        },
        "required": ["issueKey"],
    },
)
async def tool_jira_transition_issue(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_key = inp.get("issueKey") if inp.get("issueKey") is not None else inp.get("issue_key")
    issue_key = extract_issue_key(raw_key)
    raw_tid = inp.get("transition_id") if inp.get("transition_id") is not None else inp.get("transitionId")
    if isinstance(raw_tid, bool):
        raise ValueError("transition_id must be a non-empty string")
    raw_name = inp.get("name")
    tid = str(raw_tid).strip() if raw_tid is not None and str(raw_tid).strip() else ""
    matched_name = ""

    if not tid:
        name = str(raw_name or "").strip()
        if not name:
            raise ValueError("Either 'transition_id' or 'name' is required")
        transitions = await jira.get_transitions(issue_key)
        target_low = name.lower()
        for t in transitions:
            if str(t.get("name") or "").strip().lower() == target_low:
                tid = str(t.get("id") or "").strip()
                matched_name = str(t.get("name") or "")
                break
        if not tid:
            for t in transitions:
                to_name = str((t.get("to") or {}).get("name") or "").strip().lower() if isinstance(t.get("to"), dict) else ""
                if to_name == target_low:
                    tid = str(t.get("id") or "").strip()
                    matched_name = str(t.get("name") or "")
                    break
        if not tid:
            avail = ", ".join(str(t.get("name") or "") for t in transitions if t.get("name")) or "(none)"
            raise ValueError(f"Transition {name!r} not available for {issue_key}. Available: {avail}")

    await jira.transition_issue(issue_key, tid)

    comment_id: Optional[str] = None
    comment_text = str(inp.get("comment") or "").strip()
    if comment_text:
        c_res = await jira.add_comment(issue_key, comment_text)
        comment_id = str(c_res.get("id") or "") or None

    out: Dict[str, Any] = {
        "ok": True,
        "issueKey": issue_key,
        "transitionId": tid,
        "url": jira.browse_url(issue_key),
    }
    if matched_name:
        out["transitionName"] = matched_name
    if comment_id:
        out["commentId"] = comment_id
    return out


@conn.mcp_tool(
    name="jira_update_issue",
    domain="issue",
    description="Update allowed fields (summary, description, labels, priority, assignee) on a Jira issue.",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "issueKey": {"type": "string", "description": "Jira issue key (e.g. PROJ-123)."},
            "summary": {"type": "string", "description": "New issue summary."},
            "description": {"type": "string", "description": "New issue description (converted to ADF on Cloud)."},
            "labels": {"type": "array", "items": {"type": "string"}, "description": "Complete replacement list of labels."},
            "priority": {"type": "string", "description": "Priority name (e.g. High, Medium, Low)."},
            "assignee": {
                "type": "string",
                "description": "Assignee accountId (Cloud) or username (Server); empty string or 'unassigned' clears assignee.",
            },
        },
        "required": ["issueKey"],
    },
)
async def tool_jira_update_issue(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_key = inp.get("issueKey") if inp.get("issueKey") is not None else inp.get("issue_key")
    issue_key = extract_issue_key(raw_key)

    extra_keys = sorted(k for k in inp.keys() if k not in ALLOWED_UPDATE_FIELDS and k not in ("issueKey", "issue_key"))
    if extra_keys:
        raise ValueError(
            f"Unsupported update field(s): {', '.join(extra_keys)}. "
            f"Allowed fields: {', '.join(sorted(ALLOWED_UPDATE_FIELDS))}"
        )

    cfg = jira.get_config()
    fields: Dict[str, Any] = {}

    if "summary" in inp and inp["summary"] is not None:
        summary = str(inp["summary"]).strip()
        if not summary:
            raise ValueError("summary must be a non-empty string")
        fields["summary"] = summary

    if "description" in inp and inp["description"] is not None:
        desc = str(inp["description"])
        fields["description"] = text_to_adf(desc) if cfg.is_cloud else desc

    if "labels" in inp and inp["labels"] is not None:
        raw_labels = inp["labels"]
        if not isinstance(raw_labels, list) or not all(isinstance(x, str) for x in raw_labels):
            raise ValueError("labels must be an array of strings")
        fields["labels"] = [lbl.strip() for lbl in raw_labels if lbl.strip()]

    if "priority" in inp and inp["priority"] is not None:
        prio = str(inp["priority"]).strip()
        if not prio:
            raise ValueError("priority must be a non-empty string")
        fields["priority"] = {"name": prio}

    if "assignee" in inp:
        raw_assignee = inp["assignee"]
        if raw_assignee is None:
            fields["assignee"] = None
        else:
            assignee_str = str(raw_assignee).strip()
            if not assignee_str or assignee_str.lower() == "unassigned":
                fields["assignee"] = None
            elif cfg.is_cloud:
                fields["assignee"] = {"accountId": assignee_str}
            else:
                fields["assignee"] = {"name": assignee_str}

    if not fields:
        raise ValueError("At least one field to update must be provided (summary, description, labels, priority, assignee)")

    await jira.update_issue(issue_key, fields)
    return {
        "ok": True,
        "issueKey": issue_key,
        "updatedFields": sorted(fields.keys()),
        "url": jira.browse_url(issue_key),
    }


@conn.mcp_tool(
    name="jira_list_projects",
    domain="project",
    description="List accessible Jira projects with optional search query filtering (Cloud v3 /project/search and Server/DC v2 /project).",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Optional search text matching project key or name."},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 30},
        },
    },
)
async def tool_jira_list_projects(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_query = inp.get("query")
    if raw_query is not None and not isinstance(raw_query, str):
        raise ValueError("query must be a string")
    limit = parse_clamped_int(inp.get("limit"), 30, 1, 50)
    projects = await jira.list_projects(query=(raw_query or "").strip(), limit=limit)
    return {
        "count": len(projects),
        "projects": projects,
    }


@conn.mcp_tool(
    name="jira_search_users",
    domain="user",
    description="Search Jira users by name, username, or email (returns accountId on Cloud v3 or name/key on Server/DC v2).",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Required search query (name, username, or email fragment)."},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20},
        },
        "required": ["query"],
    },
)
async def tool_jira_search_users(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_query = inp.get("query")
    if not isinstance(raw_query, str) or not raw_query.strip():
        raise ValueError("query must be a non-empty string")
    limit = parse_clamped_int(inp.get("limit"), 20, 1, 50)
    users = await jira.search_users(raw_query.strip(), limit=limit)
    return {
        "count": len(users),
        "users": users,
    }


@conn.mcp_tool(
    name="jira_create_issue",
    domain="issue",
    description="Create a new Jira issue (formats description as ADF on Cloud v3 and plain text on Server/DC v2).",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "projectKey": {"type": "string", "description": "Target Jira project key (e.g. PROJ)."},
            "issueType": {"type": "string", "description": "Jira issue type name (e.g. Task, Bug, Story)."},
            "summary": {"type": "string", "description": "Issue summary/title."},
            "description": {"type": "string", "description": "Optional description (converted to ADF automatically on Cloud)."},
            "priority": {"type": "string", "description": "Optional priority name (e.g. High, Medium, Low)."},
            "labels": {"type": "array", "items": {"type": "string"}, "description": "Optional list of labels."},
            "assignee": {"type": "string", "description": "Optional assignee accountId (Cloud) or username (Server)."},
            "parentKey": {"type": "string", "description": "Optional parent issue key (e.g. PROJ-10) for sub-tasks or epics."},
        },
        "required": ["projectKey", "issueType", "summary"],
    },
)
async def tool_jira_create_issue(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_proj = inp.get("projectKey") if inp.get("projectKey") is not None else inp.get("project_key")
    project_key = validate_project_key(raw_proj, field_name="projectKey")

    raw_type = inp.get("issueType") if inp.get("issueType") is not None else inp.get("issue_type")
    if not isinstance(raw_type, str) or not raw_type.strip():
        raise ValueError("issueType must be a non-empty string")
    issue_type = raw_type.strip()

    raw_summary = inp.get("summary")
    if not isinstance(raw_summary, str) or not raw_summary.strip():
        raise ValueError("summary must be a non-empty string")
    summary = raw_summary.strip()

    cfg = jira.get_config()
    fields: Dict[str, Any] = {
        "project": {"key": project_key},
        "issuetype": {"name": issue_type},
        "summary": summary,
    }

    if "description" in inp and inp["description"] is not None:
        if not isinstance(inp["description"], str):
            raise ValueError("description must be a string")
        desc = inp["description"]
        fields["description"] = text_to_adf(desc) if cfg.is_cloud else desc

    if "priority" in inp and inp["priority"] is not None:
        if not isinstance(inp["priority"], str) or not inp["priority"].strip():
            raise ValueError("priority must be a non-empty string")
        fields["priority"] = {"name": inp["priority"].strip()}

    if "labels" in inp and inp["labels"] is not None:
        raw_labels = inp["labels"]
        if not isinstance(raw_labels, list) or not all(isinstance(x, str) for x in raw_labels):
            raise ValueError("labels must be an array of strings")
        fields["labels"] = [lbl.strip() for lbl in raw_labels if lbl.strip()]

    if "assignee" in inp and inp["assignee"] is not None:
        if not isinstance(inp["assignee"], str):
            raise ValueError("assignee must be a string")
        assignee_str = inp["assignee"].strip()
        if assignee_str and assignee_str.lower() != "unassigned":
            fields["assignee"] = {"accountId": assignee_str} if cfg.is_cloud else {"name": assignee_str}

    raw_parent = inp.get("parentKey") if inp.get("parentKey") is not None else inp.get("parent_key")
    if raw_parent is not None and str(raw_parent).strip():
        parent_key = extract_issue_key(raw_parent, field_name="parentKey")
        fields["parent"] = {"key": parent_key}

    res = await jira.create_issue(fields)
    created_key = str(res.get("key") or "").strip()
    created_id = str(res.get("id") or "").strip()
    url = jira.browse_url(created_key) if ISSUE_KEY_RE.fullmatch(created_key) else (
        f"{cfg.base_url}/browse/{urllib.parse.quote(created_key, safe='')}" if created_key else None
    )
    return {
        "ok": True,
        "key": created_key,
        "id": created_id,
        "url": url,
    }


# ---------- Dynamic Watch Rules MCP Tools & Poll Wake ----------

_watch_rules_lock: asyncio.Lock = asyncio.Lock()
_watch_rules_lock_loop: Optional[asyncio.AbstractEventLoop] = None
_poll_wake_event: asyncio.Event = asyncio.Event()
_poll_wake_event_loop: Optional[asyncio.AbstractEventLoop] = None


def _get_watch_rules_lock() -> asyncio.Lock:
    global _watch_rules_lock, _watch_rules_lock_loop
    loop = asyncio.get_running_loop()
    if _watch_rules_lock_loop is not loop:
        _watch_rules_lock = asyncio.Lock()
        _watch_rules_lock_loop = loop
    return _watch_rules_lock


def _get_poll_wake_event() -> asyncio.Event:
    global _poll_wake_event, _poll_wake_event_loop
    loop = asyncio.get_running_loop()
    if _poll_wake_event_loop is not loop:
        was_set = _poll_wake_event.is_set()
        _poll_wake_event = asyncio.Event()
        if was_set:
            _poll_wake_event.set()
        _poll_wake_event_loop = loop
    return _poll_wake_event


@conn.mcp_tool(
    name="jira_get_watch_rules",
    domain="watch_rule",
    description="Inspect current effective Jira polling watch rules (runtime KV override or static config defaults) and external MCP bridge status.",
    read_only=True,
    destructive=False,
    input_schema={"type": "object", "properties": {}},
)
async def tool_jira_get_watch_rules(inp: Dict[str, Any]) -> Dict[str, Any]:
    _ = inp
    cfg = poller._client.get_config()
    if not poller._watch_rules_loaded:
        try:
            await poller.load_watch_rules()
        except RuntimeError as exc:
            if "not connected" not in str(exc).lower():
                raise
    rules = poller.get_effective_watch_rules(cfg)
    return {
        "source": rules.source,
        "projects": list(rules.projects),
        "jql": rules.jql,
        "effectiveJql": build_effective_jql(rules.jql, projects=rules.projects),
        "watchComments": rules.watch_comments,
        "configDefaults": {
            "projects": list(cfg.projects),
            "jql": cfg.jql,
            "effectiveJql": build_effective_jql(cfg.jql, projects=cfg.projects),
            "watchComments": cfg.watch_comments,
        },
        "mcpBridge": bridge_manager.status_summary(),
    }


@conn.mcp_tool(
    name="jira_set_watch_rules",
    domain="watch_rule",
    description="Dynamically update Jira polling watch rules (replace, add_projects, remove_projects, or reset). Live-validates project keys and composed JQL before saving, seeds newly added scope silently without flooding historical tickets, and wakes polling immediately.",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "mode": {
                "type": "string",
                "enum": ["replace", "add_projects", "remove_projects", "reset"],
                "default": "replace",
                "description": "Update mode: replace, add_projects, remove_projects, or reset to static config defaults.",
            },
            "projects": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Jira project keys (max 20); also accepts a comma-separated string.",
            },
            "jql": {
                "type": "string",
                "description": "Custom JQL filter (ORDER BY is preserved safely).",
            },
            "watchComments": {
                "type": "boolean",
                "description": "Whether to emit inbound events for new comments from other users.",
            },
        },
    },
)
async def tool_jira_set_watch_rules(inp: Dict[str, Any]) -> Dict[str, Any]:
    raw_mode = inp.get("mode")
    if raw_mode is None:
        mode = "replace"
    elif isinstance(raw_mode, str) and raw_mode.strip():
        mode = raw_mode.strip().lower()
    else:
        raise ValueError("mode must be a non-empty string")
    if mode not in VALID_WATCH_RULE_MODES:
        raise ValueError(
            f"Invalid mode {mode!r}; expected one of: {', '.join(sorted(VALID_WATCH_RULE_MODES))}"
        )

    has_projects = "projects" in inp and inp["projects"] is not None
    parsed_projects: List[str] = []
    if has_projects:
        parsed_projects = parse_project_keys(inp["projects"])

    has_jql = "jql" in inp and inp["jql"] is not None
    jql_val = ""
    if has_jql:
        if not isinstance(inp["jql"], str):
            raise ValueError("jql must be a string")
        if "\x00" in inp["jql"]:
            raise ValueError("jql contains forbidden NUL byte")
        jql_val = inp["jql"].strip()

    has_wc = ("watchComments" in inp and inp["watchComments"] is not None) or (
        "watch_comments" in inp and inp["watch_comments"] is not None
    )
    raw_wc = inp["watchComments"] if ("watchComments" in inp and inp["watchComments"] is not None) else inp.get("watch_comments")
    watch_comments_val: Optional[bool] = None
    if has_wc:
        if not isinstance(raw_wc, bool):
            raise ValueError("watchComments must be a boolean")
        watch_comments_val = raw_wc

    async with _get_watch_rules_lock():
        cfg = poller._client.get_config()
        if not poller._watch_rules_loaded:
            await poller.load_watch_rules()
        cur = poller.get_effective_watch_rules(cfg)

        if mode == "reset":
            scope_expanded = _watch_scope_expanded(cur.projects, cur.jql, list(cfg.projects), cfg.jql)
            if scope_expanded:
                await poller.load_state()
                poller.arm_seed_new_issues_once()
                await poller.save_state()
            await poller._conn.kv_set(KV_WATCH_RULES_KEY, None)
            poller._watch_rules_override = None
            poller._watch_rules_loaded = True
            _get_poll_wake_event().set()
            updated = poller.get_effective_watch_rules(cfg)
            return {
                "ok": True,
                "mode": mode,
                "source": updated.source,
                "projects": list(updated.projects),
                "jql": updated.jql,
                "effectiveJql": build_effective_jql(updated.jql, projects=updated.projects),
                "watchComments": updated.watch_comments,
                "seedNewIssuesPending": bool(poller.state.seed_new_issues_once),
                "configDefaults": {
                    "projects": list(cfg.projects),
                    "jql": cfg.jql,
                    "effectiveJql": build_effective_jql(cfg.jql, projects=cfg.projects),
                    "watchComments": cfg.watch_comments,
                },
            }

        if mode == "replace":
            if not (has_projects or has_jql or has_wc):
                raise ValueError("At least one of projects, jql, or watchComments must be provided for mode 'replace'")
            new_projects = list(parsed_projects) if has_projects else list(cur.projects)
            new_jql = (jql_val or DEFAULT_JQL) if has_jql else cur.jql
            new_watch_comments = watch_comments_val if watch_comments_val is not None else cur.watch_comments
            projects_to_validate = list(new_projects)
        elif mode == "add_projects":
            if not has_projects or not parsed_projects:
                raise ValueError("projects must contain at least one Jira project key for mode 'add_projects'")
            merged = list(cur.projects)
            existing = set(merged)
            for pk in parsed_projects:
                if pk not in existing:
                    merged.append(pk)
                    existing.add(pk)
            new_projects = merged
            new_jql = (jql_val or DEFAULT_JQL) if has_jql else cur.jql
            new_watch_comments = watch_comments_val if watch_comments_val is not None else cur.watch_comments
            projects_to_validate = list(parsed_projects)
        else:  # remove_projects
            if not has_projects or not parsed_projects:
                raise ValueError("projects must contain at least one Jira project key for mode 'remove_projects'")
            remove_set = set(parsed_projects)
            new_projects = [pk for pk in cur.projects if pk not in remove_set]
            new_jql = (jql_val or DEFAULT_JQL) if has_jql else cur.jql
            new_watch_comments = watch_comments_val if watch_comments_val is not None else cur.watch_comments
            projects_to_validate = list(new_projects)

        if len(new_projects) > MAX_WATCH_PROJECTS:
            raise ValueError(
                f"At most {MAX_WATCH_PROJECTS} watched Jira projects are allowed (got {len(new_projects)})"
            )

        # Live validation BEFORE mutating KV or in-memory state.
        for pk in projects_to_validate:
            try:
                await poller._client.get_project(pk)
            except Exception as exc:
                raise ValueError(f"Jira project {pk!r} validation failed: {redact_urls_in_text(str(exc))}") from exc

        effective_jql = build_effective_jql(new_jql, projects=new_projects)
        try:
            await poller._client.search_issues(effective_jql, max_issues=1, fields=["summary"])
        except Exception as exc:
            raise ValueError(
                f"Jira watch JQL validation failed for {effective_jql!r}: {redact_urls_in_text(str(exc))}"
            ) from exc

        override_payload: Dict[str, Any] = {
            "projects": new_projects,
            "jql": new_jql,
            "watchComments": new_watch_comments,
        }
        scope_expanded = _watch_scope_expanded(cur.projects, cur.jql, new_projects, new_jql)
        # Arm and persist seed_new_issues_once BEFORE publishing watch rules to KV/memory so a
        # concurrent poll or crash-restart can never read the expanded rules without seed protection.
        if scope_expanded:
            await poller.load_state()
            poller.arm_seed_new_issues_once()
            await poller.save_state()

        await poller._conn.kv_set(
            KV_WATCH_RULES_KEY,
            json.dumps(override_payload, ensure_ascii=False, separators=(",", ":")),
        )
        poller._watch_rules_override = dict(override_payload)
        poller._watch_rules_loaded = True

        _get_poll_wake_event().set()
        updated = poller.get_effective_watch_rules(cfg)
        return {
            "ok": True,
            "mode": mode,
            "source": updated.source,
            "projects": list(updated.projects),
            "jql": updated.jql,
            "effectiveJql": build_effective_jql(updated.jql, projects=updated.projects),
            "watchComments": updated.watch_comments,
            "seedNewIssuesPending": bool(poller.state.seed_new_issues_once),
            "configDefaults": {
                "projects": list(cfg.projects),
                "jql": cfg.jql,
                "effectiveJql": build_effective_jql(cfg.jql, projects=cfg.projects),
                "watchComments": cfg.watch_comments,
            },
        }


# ---------- Background Polling Loop ----------

_poll_task: Optional[asyncio.Task[None]] = None


def _get_stop_event() -> asyncio.Event:
    loop = asyncio.get_running_loop()
    ev = conn._stop
    bound_loop = getattr(ev, "_loop", None)
    if bound_loop is not None and bound_loop is not loop:
        was_set = ev.is_set()
        ev = asyncio.Event()
        if was_set:
            ev.set()
        conn._stop = ev
    return ev


async def _wait_stop_or_wake(timeout_sec: float) -> bool:
    """Wait until conn._stop is set, _poll_wake_event is set, or timeout expires.

    Returns True if conn._stop is set (caller should exit), False if woken or timed out.
    """
    stop_event = _get_stop_event()
    wake_event = _get_poll_wake_event()
    if stop_event.is_set():
        return True
    if wake_event.is_set():
        wake_event.clear()
        return False
    stop_task = asyncio.create_task(stop_event.wait())
    wake_task = asyncio.create_task(wake_event.wait())
    try:
        done, pending = await asyncio.wait(
            {stop_task, wake_task},
            timeout=max(0.0, float(timeout_sec)),
            return_when=asyncio.FIRST_COMPLETED,
        )
        for p in pending:
            p.cancel()
        if pending:
            await asyncio.gather(*pending, return_exceptions=True)
        for t in done:
            with contextlib.suppress(asyncio.CancelledError):
                t.result()
        if wake_task in done and wake_event.is_set():
            wake_event.clear()
        return stop_event.is_set()
    finally:
        for t in (stop_task, wake_task):
            if not t.done():
                t.cancel()
                with contextlib.suppress(BaseException):
                    await t


async def jira_poll_loop() -> None:
    try:
        cfg = jira.get_config()
    except ValueError as exc:
        await status_aggregator.set_component("poll", "degraded", f"Configure Jira credentials: {exc}")
        return

    backoff = 5.0

    while not conn._stop.is_set():
        try:
            cfg = jira.get_config()
            if not poller._identity_loaded:
                await poller.ensure_identity()
            await poller.poll_once()
            backoff = 5.0
            await status_aggregator.set_component(
                "poll",
                "ok",
                f"Jira connected ({cfg.auth_mode}, user={jira.self_display_name or 'authenticated'})",
            )
            sleep_sec: float = float(cfg.poll_interval_sec)
        except asyncio.CancelledError:
            raise
        except JiraHttpError as exc:
            safe_err = redact_urls_in_text(str(exc))
            sys.stderr.write(f"[jira] poll error: {safe_err}\n")
            sys.stderr.flush()
            if exc.status_code == 429:
                wait_sec = max(float(cfg.poll_interval_sec), float(exc.retry_after_sec or 60))
                with contextlib.suppress(Exception):
                    await status_aggregator.set_component(
                        "poll",
                        "degraded",
                        f"Jira rate-limited (HTTP 429); retrying in {int(wait_sec)}s",
                    )
                sleep_sec = wait_sec
            elif exc.status_code in (401, 403):
                with contextlib.suppress(Exception):
                    await status_aggregator.set_component("poll", "error", safe_err[:160])
                sleep_sec = min(max(float(cfg.poll_interval_sec), 60.0), 300.0)
            else:
                with contextlib.suppress(Exception):
                    await status_aggregator.set_component("poll", "degraded", f"Jira API error: {safe_err[:140]}")
                sleep_sec = backoff
                backoff = min(backoff * 2.0, 300.0)
        except Exception as exc:
            safe_err = redact_urls_in_text(str(exc))
            sys.stderr.write(f"[jira] poll error: {safe_err}\n")
            sys.stderr.flush()
            with contextlib.suppress(Exception):
                await status_aggregator.set_component("poll", "degraded", f"Jira polling error: {safe_err[:140]}")
            sleep_sec = backoff
            backoff = min(backoff * 2.0, 300.0)

        if await _wait_stop_or_wake(sleep_sec):
            return


@conn.on_ready
async def on_ready() -> None:
    global _poll_task
    # Force status re-emission after a daemon restart / WebSocket reconnect.
    status_aggregator._last_reported = None
    if status_aggregator._states:
        first_key, (first_state, first_detail) = next(iter(status_aggregator._states.items()))
        await status_aggregator.set_component(first_key, first_state, first_detail)
    try:
        cfg = jira.get_config()
    except ValueError:
        cfg = None
    if cfg is not None:
        bridge_cfg, bridge_factory = build_jira_bridge_spec(cfg)
        bridge_manager.start_background(bridge_cfg, bridge_factory)
    if _poll_task is not None and not _poll_task.done():
        return
    _poll_task = conn._spawn_task(jira_poll_loop())


@conn.on_shutdown
async def on_shutdown() -> None:
    global _poll_task
    task = _poll_task
    _poll_task = None
    if task is not None and not task.done():
        task.cancel()
        with contextlib.suppress(asyncio.CancelledError, Exception):
            await task
    stop_fn = getattr(bridge_manager, "stop", None)
    if callable(stop_fn):
        await stop_fn()
    else:
        await bridge_manager.close()


# ---------- CLI Credential Verification (--check-config) ----------


def _check_config(cfg_override: Optional[Dict[str, Any]] = None) -> Tuple[int, Dict[str, Any]]:
    raw_cfg = cfg_override if cfg_override is not None else conn.config
    try:
        cfg = JiraConfig.from_dict(raw_cfg)
    except ValueError as exc:
        return 1, {"ok": False, "error": str(exc)}

    # Security boundary: validate external MCP command syntax and binary presence without ever executing it.
    if cfg.mcp_mode == MCP_MODE_EXTERNAL:
        cmd = validate_cli_command(cfg.external_mcp_command, "externalMcpCommand") or DEFAULT_EXTERNAL_MCP_COMMAND
        if cfg.external_mcp_args:
            try:
                parse_cli_args(cfg.external_mcp_args, "externalMcpArgs")
            except ValueError as exc:
                return 1, {"ok": False, "error": str(exc)}
        if os.path.isabs(cmd):
            if not os.path.isfile(cmd):
                found = None
            elif os.name != "nt" and not os.access(cmd, os.X_OK):
                return 1, {
                    "ok": False,
                    "error": (
                        f"External MCP executable {cmd!r} is not executable (missing execute permission). "
                        "Grant execute permission (chmod +x) or switch mcpMode to 'builtin'."
                    ),
                }
            else:
                found = cmd
        else:
            found = shutil.which(cmd)
        if not found:
            hint = (
                " Install uv (https://docs.astral.sh/uv/) or configure externalMcpCommand / switch mcpMode to 'builtin'."
                if _is_uvx_command(cmd)
                else " Check externalMcpCommand or switch mcpMode to 'builtin'."
            )
            return 1, {
                "ok": False,
                "error": f"External MCP executable {cmd!r} was not found.{hint}",
            }

    client = JiraClient(config=cfg)
    try:
        myself = client._http_sync(cfg, "GET", f"/rest/api/{cfg.api_version}/myself", timeout=8.0)
    except JiraHttpError as exc:
        return 1, {"ok": False, "error": str(exc)}
    except Exception as exc:
        return 1, {"ok": False, "error": f"Unable to reach Jira API: {redact_urls_in_text(str(exc))}"}

    if not isinstance(myself, dict):
        return 1, {"ok": False, "error": "Unexpected non-object response from Jira /myself endpoint"}
    display_name = _extract_user_name(myself)
    user_id = _extract_user_id(myself)
    if not display_name and not user_id:
        return 1, {"ok": False, "error": "Jira /myself response did not include user identity fields"}
    return 0, {"ok": True, "detail": f"Authenticated as {display_name or user_id}"}


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        code, result = _check_config()
        print(json.dumps(result, ensure_ascii=False))
        raise SystemExit(code)
    asyncio.run(conn.run())
