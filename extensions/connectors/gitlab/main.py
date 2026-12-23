#!/usr/bin/env python3
"""Official GitLab (Cloud & Self-Hosted) Connector for Yi Console (YCP v1.0).

Zero external pip dependencies (Python 3.10+ stdlib + `extensions/sdks/python/yi_connector.py`):
- Supports GitLab Cloud (`https://gitlab.com`) and Self-Hosted instances including sub-path mounts
  (e.g. `https://git.corp.local/gitlab` -> `/gitlab/api/v4`) and custom private CA bundles.
- Hardened HTTP client: disables 3xx redirects (`NoRedirectHandler`) so `PRIVATE-TOKEN` never
  leaks, strictly URL-encodes nested subgroup paths (`org%2Fsub%2Frepo`), redacts tokens and
  query parameters from all logs/errors, and honors HTTP 429 + `Retry-After` backoff.
- Anti-N+1 incremental polling with bounded LRU KV state (< 32 KiB):
  - Todos (`If-None-Match` ETag / 304 support, `addressed=True`)
  - MR & Issue comments (fetches `/notes` ONLY for items updated past cursor, filters system
    notes and self-authored notes to prevent feedback loops, preserves `discussion_id`)
  - Failed CI/CD pipelines (with failed job summaries, `priority="high"`, `meta.severity="high"`)
  - Dynamic AI-configurable watch rules persisted in YCP KV with 0-flood baseline on newly added projects
- Strict thread scoping (`gitlab:<project_enc>:mr:<iid>`, `issue:<iid>`, `pipeline:<pid>`),
  outbound replies to MR/Issue/discussion/commit targets, paginated `context/read`, 12 built-in MCP
  tools, and optional warm upstream MCP federation (`gitlab_ext` stdio or GitLab 18.x `gitlab_native` HTTP).
"""

from __future__ import annotations

import asyncio
import contextlib
import email.utils
import json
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
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Tuple

SDK_DIR = Path(__file__).resolve().parents[2] / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError, YcpConnector  # noqa: E402
from yi_mcp_bridge import (  # noqa: E402
    BridgeRuntimeConfig,
    HttpMcpUpstream,
    McpBridgeManager,
    StatusAggregator,
    StdioMcpUpstream,
    build_sanitized_subprocess_env,
    parse_cli_args,
    validate_cli_command,
)

CONNECTOR_NAME = "gitlab"
CONNECTOR_VERSION = "1.0.0"
USER_AGENT = f"yi-console-gitlab-connector/{CONNECTOR_VERSION}"

PROMPT_HINT = """GitLab (Cloud & Self-Hosted) connector.
- Thread IDs are strictly thread-scoped: `gitlab:<project_enc>:mr:<iid>`, `gitlab:<project_enc>:issue:<iid>`, or `gitlab:<project_enc>:pipeline:<pid>`.
- Replying to an MR or Issue thread posts a GitLab comment directly; when `discussion_id` (or `replyToId`) is set, replies land inside that MR/Issue discussion thread.
- Pending Todos are marked `addressed: true`; failed CI/CD pipelines emit with `priority: "high"` and `meta.severity: "high"`.
- Exposes built-in standard MCP server `gitlab` (discover tools progressively via `yi_mcp` `mcp_guide("gitlab")`), including issue/pipeline/job-trace inspection (`gitlab_list_issues`, `gitlab_list_pipelines`, `gitlab_get_job_trace`) and dynamic runtime watch-rule controls (`gitlab_get_watch_rules`, `gitlab_set_watch_rules`).
- When `mcpMode` is set to `external` or `native`, federated upstream tools appear as a separate MCP server (`gitlab_ext` or `gitlab_native`) alongside the built-in `gitlab` server.
"""

KV_STATE_KEY = "gitlab_poll_state_v1"
KV_WATCH_RULES_KEY = "gitlab_watch_rules_v1"
MAX_WATCH_PROJECTS = 20
MCP_MODES = ("builtin", "external", "native")
DEFAULT_EXTERNAL_MCP_COMMAND = "npx"
DEFAULT_EXTERNAL_MCP_ARGS = ("-y", "@zereight/mcp-gitlab@3.4.3")
DEFAULT_EXTERNAL_MCP_TOOLSETS = "core,pipelines"
# Keep persisted state well under 32 KiB (safely below YCP's 64 KiB kv/set limit).
MAX_KV_STATE_BYTES = 28 * 1024
MAX_HTTP_RESPONSE_BYTES = 16 * 1024 * 1024
MAX_JOB_TRACE_DOWNLOAD_BYTES = 2 * 1024 * 1024
DEFAULT_JOB_TRACE_MAX_BYTES = 16384
MIN_JOB_TRACE_MAX_BYTES = 1024
MAX_JOB_TRACE_MAX_BYTES = 16384
DEFAULT_HTTP_TIMEOUT_SEC = 20.0
CHECK_CONFIG_TIMEOUT_SEC = 10.0

DEFAULT_POLL_INTERVAL_SEC = 30
MIN_POLL_INTERVAL_SEC = 10
MAX_POLL_INTERVAL_SEC = 3600

DEFAULT_MAX_ITEMS_PER_POLL = 25
MIN_ITEMS_PER_POLL = 1
MAX_ITEMS_PER_POLL = 100

DEFAULT_MAX_DIFF_CHARS = 12000
MIN_DIFF_CHARS = 500
MAX_DIFF_CHARS = 40000
MAX_DIFF_FILES = 100

MAX_SEEN_TODOS = 300
MAX_SEEN_NOTES = 500
MAX_SEEN_PIPELINES = 300
MAX_CURSORS = 120
MAX_BOUNDARY_IDS_PER_CURSOR = 50
MAX_ETAGS = 64
MAX_ETAG_LEN = 256

LOOPBACK_HOSTS = frozenset({"localhost", "127.0.0.1", "::1"})
GITLAB_JOB_SCOPES = (
    "created",
    "pending",
    "running",
    "failed",
    "success",
    "canceled",
    "skipped",
    "waiting_for_resource",
    "manual",
)
GITLAB_PIPELINE_STATUSES = (
    "created",
    "waiting_for_resource",
    "preparing",
    "pending",
    "running",
    "success",
    "failed",
    "canceled",
    "skipped",
    "manual",
    "scheduled",
)
NOTE_CURSOR_SKEW_GRACE_SEC = 60
DISCUSSION_ID_RE = re.compile(r"\A[A-Za-z0-9_-]{1,128}\Z")
COMMIT_SHA_RE = re.compile(r"\A[0-9a-fA-F]{7,64}\Z")
EVENT_ACTION_RE = re.compile(r"[^a-z0-9_]+")
_URL_QUERY_RE = re.compile(r"((?:wss?|https?)://[^\s'\"<>?#]+)\?[^\s'\"<>#]+", re.IGNORECASE)
_GITLAB_TOKEN_RE = re.compile(
    r"\b(?:glpat|gldt|glrt|glptt|gloas|glsoat|glcbt|glft|glagent)-[A-Za-z0-9_.-]{6,}\b",
    re.IGNORECASE,
)
_AUTH_HDR_RE = re.compile(
    r"(?i)(PRIVATE-TOKEN\s*[:=]\s*|Bearer\s+|private_token=)([^\s&'\",;]+)"
)
_CONTROL_CHAR_RE = re.compile(r"[\x00-\x1f\x7f]")

conn = YcpConnector(
    name=CONNECTOR_NAME,
    version=CONNECTOR_VERSION,
    capabilities=["inbox", "outbox", "mcp", "resources.context"],
    prompt_hint=PROMPT_HINT,
    mcp_server_name="gitlab",
    mcp_description=(
        "GitLab Cloud & Self-Hosted MCP server "
        "(list projects/MRs/issues/pipelines, inspect MRs/issues/jobs/traces, "
        "manage watch rules, post comments, create MRs)"
    ),
)

def resolve_gitlab_tool_domain(name: str, raw_tool: Optional[Dict[str, Any]] = None) -> str:
    """Classify a GitLab MCP tool into its semantic GitLab domain (connector-owned rules)."""
    del raw_tool
    norm = name.strip().lower()
    if norm.startswith("gitlab_"):
        norm = norm[len("gitlab_"):]
    tokens = set(t for t in re.split(r"[^a-z0-9]+", norm) if t)
    if not tokens:
        return "other"
    if "watch" in tokens and ("rule" in tokens or "rules" in tokens):
        return "watch_rule"
    if "merge_request" in norm or tokens & {"mr", "mrs"}:
        return "merge_request"
    if tokens & {"pipeline", "pipelines", "job", "jobs", "artifact", "artifacts", "runner", "runners", "trigger", "triggers"}:
        return "pipeline"
    if tokens & {"issue", "issues"} or "work_item" in norm:
        return "issue"
    if tokens & {"branch", "branches", "tag", "tags", "ref", "refs"}:
        return "branch"
    if tokens & {"commit", "commits", "diff", "diffs", "cherry", "revert"}:
        return "commit"
    if tokens & {"file", "files", "tree", "blob", "blobs", "repository", "repositories", "repo"}:
        return "file"
    if tokens & {"release", "releases", "package", "packages", "registry"}:
        return "release"
    if tokens & {"wiki", "wikis", "snippet", "snippets"}:
        return "wiki"
    if tokens & {"milestone", "milestones", "iteration", "iterations"}:
        return "milestone"
    if tokens & {"label", "labels", "badge", "badges"}:
        return "label"
    if tokens & {"epic", "epics"}:
        return "epic"
    if tokens & {"note", "notes", "discussion", "discussions", "comment", "comments"}:
        return "note"
    if tokens & {"project", "projects", "namespace", "namespaces", "group", "groups", "fork", "search"}:
        return "project"
    if tokens & {"user", "users", "member", "members", "todo", "todos", "event", "events"}:
        return "user"
    return "other"


status_aggregator = StatusAggregator(conn)
bridge_manager = McpBridgeManager(conn, status_aggregator, domain_resolver=resolve_gitlab_tool_domain)

for _extra in (conn.config.get("extraMcpServers") or []):
    if isinstance(_extra, dict) and _extra.get("name"):
        conn.expose_mcp_server(_extra)


# ---------- Redaction, Validation, TLS & Security Helpers ----------


def redact_url_query(url: str) -> str:
    """Strip query parameters from a URL before logging or returning error strings."""
    parsed = urllib.parse.urlsplit(url)
    if not parsed.query:
        return url
    return urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, parsed.path, "<redacted>", parsed.fragment))


def redact_sensitive(text: str, tokens: Iterable[str] = ()) -> str:
    """Redact configured tokens, GitLab token patterns, auth headers, and URL query strings."""
    if not text:
        return ""
    out = _URL_QUERY_RE.sub(r"\1?<redacted>", str(text))
    for tok in tokens:
        if isinstance(tok, str) and tok:
            out = out.replace(tok, "<redacted>")
    out = _GITLAB_TOKEN_RE.sub("<redacted>", out)
    out = _AUTH_HDR_RE.sub(r"\1<redacted>", out)
    return out


def validate_gitlab_base_url(raw_url: str) -> str:
    """Validate and normalize a GitLab base URL (supports sub-path mounts).

    - Enforces `https://` for remote hosts; allows `http://` strictly for loopback hosts
      (`localhost`, `127.0.0.1`, `::1`) to support local mock testing.
    - Rejects embedded credentials, query strings, params, fragments, double slashes, and `..`.
    - Normalizes trailing slashes and strips a redundant trailing `/api/v4` suffix.
    """
    if not isinstance(raw_url, str) or not raw_url.strip():
        raise ValueError("GitLab baseUrl is required")
    raw = raw_url.strip()
    if _CONTROL_CHAR_RE.search(raw):
        raise ValueError("GitLab baseUrl contains invalid control characters")
    parsed = urllib.parse.urlparse(raw)
    scheme = (parsed.scheme or "").lower()
    host = (parsed.hostname or "").strip()
    if not host:
        raise ValueError(f"GitLab baseUrl must include a valid hostname, got {redact_sensitive(raw)!r}")
    if scheme == "http":
        if host.lower() not in LOOPBACK_HOSTS:
            raise ValueError(
                "GitLab baseUrl must use https:// for non-loopback hosts "
                "(http:// is only permitted for localhost, 127.0.0.1, or ::1)"
            )
    elif scheme != "https":
        raise ValueError(f"GitLab baseUrl must use https:// (or loopback http://), got scheme {scheme!r}")
    if parsed.username or parsed.password or parsed.params or parsed.query or parsed.fragment:
        raise ValueError("GitLab baseUrl must not include credentials, params, query, or fragment")
    # Trigger stdlib port validation (raises ValueError for out-of-range/non-numeric ports).
    port = parsed.port

    raw_path = parsed.path or ""
    if "//" in raw_path:
        raise ValueError("GitLab baseUrl path must not contain empty path segments ('//')")
    segments = [seg for seg in raw_path.split("/") if seg]
    for seg in segments:
        if seg in (".", ".."):
            raise ValueError("GitLab baseUrl path must not contain '.' or '..' segments")
    if len(segments) >= 2 and segments[-2:] == ["api", "v4"]:
        segments = segments[:-2]
    clean_path = ("/" + "/".join(segments)) if segments else ""

    host_fmt = f"[{host}]" if ":" in host else host
    netloc = f"{host_fmt}:{port}" if port is not None else host_fmt
    return f"{scheme}://{netloc}{clean_path}"


def normalize_project_ref(project: Any) -> str:
    """Validate and normalize a GitLab project path (`group/sub/repo`) or numeric project ID."""
    if isinstance(project, int) and not isinstance(project, bool) and project > 0:
        return str(project)
    if not isinstance(project, str):
        raise ValueError("GitLab project must be a non-empty string or numeric ID")
    raw = project.strip().strip("/")
    if not raw:
        raise ValueError("GitLab project must not be empty")
    if _CONTROL_CHAR_RE.search(raw) or any(ch in raw for ch in ("?", "#", "\\", " ", "\t", "\n", "\r")):
        raise ValueError(f"Invalid GitLab project identifier: {raw!r}")
    if "//" in raw:
        raise ValueError(f"Invalid GitLab project path (empty segment): {raw!r}")
    segments = raw.split("/")
    for seg in segments:
        if not seg or seg in (".", ".."):
            raise ValueError(f"Invalid GitLab project path segment in {raw!r}")
    return "/".join(segments)


def encode_project(project: Any) -> str:
    """URL-encode a validated GitLab project path (`org/sub/repo` -> `org%2Fsub%2Frepo`)."""
    return urllib.parse.quote(normalize_project_ref(project), safe="")


def validate_positive_int(value: Any, field_name: str) -> int:
    """Parse and validate a positive integer identifier (MR/Issue IID or Pipeline ID)."""
    if isinstance(value, (bool, float)) or value is None:
        raise ValueError(f"{field_name} must be a positive integer")
    if isinstance(value, int):
        num = value
    elif isinstance(value, str):
        raw = value.strip()
        if not raw or not re.fullmatch(r"\d+", raw):
            raise ValueError(f"{field_name} must be a positive integer")
        num = int(raw)
    else:
        raise ValueError(f"{field_name} must be a positive integer")
    if num <= 0:
        raise ValueError(f"{field_name} must be a positive integer")
    return num


def parse_strict_bool(value: Any, field_name: str, *, default: bool) -> bool:
    """Require an explicit JSON boolean (or None for default); reject truthy strings like 'false'."""
    if value is None:
        return default
    if isinstance(value, bool):
        return value
    raise ValueError(f"{field_name} must be a boolean")


def parse_strict_int(
    value: Any,
    field_name: str,
    *,
    default: int,
    min_val: int,
    max_val: int,
) -> int:
    """Require an integer within [min_val, max_val]; reject booleans, floats, strings, and out-of-range values."""
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{field_name} must be an integer")
    if value < min_val or value > max_val:
        raise ValueError(f"{field_name} must be between {min_val} and {max_val}")
    return value


def parse_strict_str(
    value: Any,
    field_name: str,
    *,
    required: bool = False,
    default: str = "",
    strip: bool = True,
) -> str:
    """Require a JSON string value; reject numbers, lists, dicts, and booleans."""
    if value is None:
        if required:
            raise ValueError(f"{field_name} is required and must be a string")
        return default
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a string")
    out = value.strip() if strip else value
    if required and not out.strip():
        raise ValueError(f"{field_name} must be a non-empty string")
    return out


def validate_discussion_id(value: Any) -> str:
    """Validate a GitLab discussion ID before interpolating it into a URL path."""
    if not isinstance(value, str) or not DISCUSSION_ID_RE.fullmatch(value.strip()):
        raise ValueError("Invalid GitLab discussion_id")
    return value.strip()


def validate_commit_sha(value: Any) -> str:
    """Validate a Git commit SHA before interpolating it into a URL path."""
    if not isinstance(value, str) or not COMMIT_SHA_RE.fullmatch(value.strip()):
        raise ValueError("Invalid GitLab commit SHA")
    return value.strip()


def make_thread_id(project: str, kind: str, ref_id: Any) -> Tuple[str, str, str]:
    """Build a canonical thread-scoped YCP thread ID for a GitLab entity."""
    proj_path = normalize_project_ref(project)
    proj_enc = urllib.parse.quote(proj_path, safe="")
    if kind in ("mr", "issue", "pipeline", "todo"):
        ref_str = str(validate_positive_int(ref_id, f"{kind} id"))
    elif kind == "commit":
        ref_str = validate_commit_sha(ref_id)
    else:
        raise ValueError(f"Unsupported GitLab thread kind: {kind!r}")
    return f"gitlab:{proj_enc}:{kind}:{ref_str}", proj_path, proj_enc


def parse_thread_id(thread_id: str) -> Optional[Tuple[str, str, str, str]]:
    """Parse `gitlab:<project_enc>:<kind>:<ref_id>` -> `(kind, project_path, project_enc, ref_id)`."""
    if not isinstance(thread_id, str):
        return None
    raw = thread_id.strip()
    parts = raw.split(":")
    if len(parts) != 4 or parts[0] != "gitlab":
        return None
    _, raw_proj, kind, raw_ref = parts
    kind = kind.strip().lower()
    if kind not in ("mr", "issue", "pipeline", "commit", "todo"):
        return None
    try:
        proj_path = normalize_project_ref(urllib.parse.unquote(raw_proj))
        proj_enc = urllib.parse.quote(proj_path, safe="")
        if kind in ("mr", "issue", "pipeline", "todo"):
            ref_str = str(validate_positive_int(raw_ref, f"{kind} id"))
        else:
            ref_str = validate_commit_sha(raw_ref)
    except ValueError:
        return None
    return kind, proj_path, proj_enc, ref_str


class NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disallow all 3xx HTTP redirects so `PRIVATE-TOKEN` is never leaked across redirects."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    def http_error_302(self, req: Any, fp: Any, code: int, msg: str, headers: Any) -> Any:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) is not allowed", headers, fp)

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def _build_ssl_context(ca_bundle_path: Optional[str] = None) -> ssl.SSLContext:
    """Create a verified TLS context supporting custom CA bundles and macOS system CA fallback."""
    bundle = (ca_bundle_path or "").strip()
    if bundle:
        if not os.path.isfile(bundle):
            raise ValueError(f"Custom CA bundle file not found: {bundle}")
        try:
            return ssl.create_default_context(cafile=bundle)
        except (ssl.SSLError, OSError) as exc:
            raise ValueError(f"Invalid or unreadable custom CA bundle {bundle!r}: {exc}") from exc

    ctx = ssl.create_default_context()
    try:
        if ctx.cert_store_stats().get("x509_ca", 0) == 0:
            ca_file: Optional[str] = None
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


_OPENER_CACHE: Dict[str, urllib.request.OpenerDirector] = {}
_OPENER_CACHE_LOCK = threading.Lock()


def _get_no_redirect_opener(ca_bundle_path: Optional[str] = None) -> urllib.request.OpenerDirector:
    key = (ca_bundle_path or "").strip()
    with _OPENER_CACHE_LOCK:
        cached = _OPENER_CACHE.get(key)
        if cached is not None:
            return cached
        ctx = _build_ssl_context(key or None)
        opener = urllib.request.build_opener(
            NoRedirectHandler,
            urllib.request.HTTPSHandler(context=ctx),
        )
        if len(_OPENER_CACHE) >= 8:
            _OPENER_CACHE.clear()
        _OPENER_CACHE[key] = opener
        return opener


# ---------- Timestamp Helpers ----------


def parse_iso_dt(value: Any) -> Optional[datetime]:
    """Parse an ISO-8601 timestamp (compatible with Python 3.10+ including trailing 'Z')."""
    if not isinstance(value, str):
        return None
    raw = value.strip()
    if not raw:
        return None
    if raw.endswith(("Z", "z")):
        raw = raw[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(raw)
    except ValueError:
        return None
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def parse_iso_ms(value: Any, fallback_ms: Optional[int] = None) -> int:
    dt = parse_iso_dt(value)
    if dt is not None:
        return int(dt.timestamp() * 1000)
    return fallback_ms if fallback_ms is not None else int(time.time() * 1000)


def format_iso_utc(dt: datetime) -> str:
    utc = dt.astimezone(timezone.utc)
    if utc.microsecond:
        ms = utc.microsecond // 1000
        return utc.strftime("%Y-%m-%dT%H:%M:%S") + f".{ms:03d}Z"
    return utc.strftime("%Y-%m-%dT%H:%M:%SZ")


def now_iso_utc() -> str:
    return format_iso_utc(datetime.now(timezone.utc))


def parse_http_date_iso(date_header: Optional[str]) -> Optional[str]:
    if not date_header:
        return None
    try:
        dt = email.utils.parsedate_to_datetime(date_header)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        return format_iso_utc(dt)
    except Exception:
        return None


def compare_iso(a: Optional[str], b: Optional[str]) -> Optional[int]:
    """Compare two ISO timestamps. Returns -1 if a < b, 0 if equal, 1 if a > b, or None."""
    da = parse_iso_dt(a)
    db = parse_iso_dt(b)
    if da is None or db is None:
        return None
    if da < db:
        return -1
    if da > db:
        return 1
    return 0


def parse_retry_after(headers: Dict[str, str]) -> Optional[int]:
    """Extract a bounded positive integer retry delay (seconds) from Retry-After or RateLimit-Reset."""
    raw = headers.get("retry-after")
    if raw:
        raw_s = raw.strip()
        try:
            sec = int(float(raw_s))
            return max(1, min(3600, sec))
        except ValueError:
            try:
                dt = email.utils.parsedate_to_datetime(raw_s)
                if dt.tzinfo is None:
                    dt = dt.replace(tzinfo=timezone.utc)
                delta = int((dt - datetime.now(timezone.utc)).total_seconds())
                return max(1, min(3600, delta))
            except Exception:
                pass
    reset_raw = headers.get("ratelimit-reset")
    if reset_raw:
        try:
            reset_ts = int(float(reset_raw.strip()))
            delta = reset_ts - int(time.time())
            if delta > 0:
                return max(1, min(3600, delta))
        except ValueError:
            pass
    return None


# ---------- Config Helpers ----------


def _cfg_dict(override: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
    if override is not None:
        return override
    return conn.config if isinstance(conn.config, dict) else {}


def cfg_str(key: str, env_key: str, default: str = "", config: Optional[Dict[str, Any]] = None) -> str:
    cfg = _cfg_dict(config)
    val = cfg.get(key)
    if isinstance(val, str) and val.strip():
        return val.strip()
    env_val = os.environ.get(env_key, "")
    if env_val.strip():
        return env_val.strip()
    return default


def cfg_bool(key: str, env_key: str, default: bool, config: Optional[Dict[str, Any]] = None) -> bool:
    cfg = _cfg_dict(config)
    val = cfg.get(key)
    if isinstance(val, bool):
        return val
    if isinstance(val, str) and val.strip():
        low = val.strip().lower()
        if low in ("true", "1", "yes", "on"):
            return True
        if low in ("false", "0", "no", "off"):
            return False
    env_val = os.environ.get(env_key, "").strip().lower()
    if env_val in ("true", "1", "yes", "on"):
        return True
    if env_val in ("false", "0", "no", "off"):
        return False
    return default


def cfg_clamped_int(
    key: str,
    env_key: str,
    default: int,
    min_val: int,
    max_val: int,
    config: Optional[Dict[str, Any]] = None,
) -> int:
    cfg = _cfg_dict(config)
    raw = cfg.get(key)
    if raw is None or raw == "":
        raw = os.environ.get(env_key)
    if raw is None or raw == "" or isinstance(raw, bool):
        return default
    try:
        num = int(raw)
    except (TypeError, ValueError):
        return default
    return max(min_val, min(max_val, num))


def parse_projects_config(config: Optional[Dict[str, Any]] = None) -> List[str]:
    """Parse configured projects from comma/newline-separated string or list."""
    cfg = _cfg_dict(config)
    raw = cfg.get("projects")
    if raw is None:
        raw = os.environ.get("GITLAB_PROJECTS", "")
    items: List[str] = []
    if isinstance(raw, list):
        candidates = [str(x) for x in raw]
    elif isinstance(raw, str):
        candidates = re.split(r"[,\n]+", raw)
    else:
        candidates = []
    seen = set()
    for part in candidates:
        cleaned = part.strip()
        if not cleaned:
            continue
        norm = normalize_project_ref(cleaned)
        if norm not in seen:
            seen.add(norm)
            items.append(norm)
    return items


def _cfg_raw(key: str, env_key: str, config: Optional[Dict[str, Any]] = None) -> Any:
    cfg = _cfg_dict(config)
    if key in cfg and cfg[key] is not None:
        return cfg[key]
    env_val = os.environ.get(env_key)
    if env_val is not None:
        return env_val
    return None


@dataclass
class WatchRules:
    projects: List[str] = field(default_factory=list)
    watch_todos: bool = True
    watch_comments: bool = True
    watch_pipelines: bool = True

    def to_dict(self) -> Dict[str, Any]:
        return {
            "projects": list(self.projects),
            "watchTodos": bool(self.watch_todos),
            "watchComments": bool(self.watch_comments),
            "watchPipelines": bool(self.watch_pipelines),
        }

    @classmethod
    def from_config(cls, cfg: "GitLabConfig") -> "WatchRules":
        return cls(
            projects=list(cfg.projects[:MAX_WATCH_PROJECTS]),
            watch_todos=bool(cfg.watch_todos),
            watch_comments=bool(cfg.watch_comments),
            watch_pipelines=bool(cfg.watch_pipelines),
        )

    @classmethod
    def from_kv_json(cls, raw: Optional[str], fallback: "WatchRules") -> Optional["WatchRules"]:
        if not raw or not isinstance(raw, str):
            return None
        try:
            obj = json.loads(raw)
        except Exception:
            return None
        if not isinstance(obj, dict):
            return None
        raw_projs = obj.get("projects")
        if isinstance(raw_projs, list):
            projs: List[str] = []
            seen = set()
            for item in raw_projs:
                try:
                    norm = normalize_project_ref(item)
                except ValueError:
                    continue
                if norm not in seen:
                    seen.add(norm)
                    projs.append(norm)
                if len(projs) >= MAX_WATCH_PROJECTS:
                    break
        else:
            projs = list(fallback.projects)
        wt = obj.get("watchTodos")
        wc = obj.get("watchComments")
        wp = obj.get("watchPipelines")
        return cls(
            projects=projs,
            watch_todos=wt if isinstance(wt, bool) else fallback.watch_todos,
            watch_comments=wc if isinstance(wc, bool) else fallback.watch_comments,
            watch_pipelines=wp if isinstance(wp, bool) else fallback.watch_pipelines,
        )


def parse_watch_projects_input(raw: Any) -> List[str]:
    """Parse watch-rule projects from a list of strings/numeric IDs or a comma-separated string."""
    if isinstance(raw, list):
        candidates: List[Any] = raw
    elif isinstance(raw, str):
        candidates = [part for part in re.split(r"[,\n]+", raw) if part.strip()]
    else:
        raise ValueError("projects must be a list of strings or a comma-separated string")
    out: List[str] = []
    seen = set()
    for item in candidates:
        if isinstance(item, bool):
            raise ValueError("projects entries must be strings or positive integer IDs")
        norm = normalize_project_ref(item)
        if norm not in seen:
            seen.add(norm)
            out.append(norm)
    return out


@dataclass
class GitLabConfig:
    base_url: str
    token: str
    projects: List[str] = field(default_factory=list)
    watch_todos: bool = True
    watch_comments: bool = True
    watch_pipelines: bool = True
    poll_interval_sec: int = DEFAULT_POLL_INTERVAL_SEC
    max_items_per_poll: int = DEFAULT_MAX_ITEMS_PER_POLL
    ca_bundle_path: str = ""
    mcp_mode: str = "builtin"
    mcp_token: str = ""
    external_mcp_command: str = ""
    external_mcp_args: str = ""
    external_mcp_toolsets: str = DEFAULT_EXTERNAL_MCP_TOOLSETS
    external_mcp_denied_tools_regex: str = ""

    def secrets(self) -> Tuple[str, ...]:
        """Return all non-empty configured secret tokens for log/error redaction."""
        return tuple(s for s in (self.token, self.mcp_token) if s)

    @classmethod
    def from_dict(cls, config: Optional[Dict[str, Any]] = None) -> "GitLabConfig":
        raw_base = cfg_str("baseUrl", "GITLAB_BASE_URL", "https://gitlab.com", config=config)
        base_url = validate_gitlab_base_url(raw_base)
        token = cfg_str("token", "GITLAB_TOKEN", "", config=config)
        projects = parse_projects_config(config=config)

        raw_mode_val = _cfg_raw("mcpMode", "GITLAB_MCP_MODE", config=config)
        if raw_mode_val is None or (isinstance(raw_mode_val, str) and not raw_mode_val.strip()):
            mcp_mode = "builtin"
        elif isinstance(raw_mode_val, str):
            mcp_mode = raw_mode_val.strip().lower()
        else:
            raise ValueError("mcpMode must be a string")
        if mcp_mode not in MCP_MODES:
            raise ValueError(f"Invalid mcpMode {mcp_mode!r}; expected one of: {', '.join(MCP_MODES)}")

        raw_mcp_token = _cfg_raw("mcpToken", "GITLAB_MCP_TOKEN", config=config)
        if raw_mcp_token is not None and not isinstance(raw_mcp_token, str):
            raise ValueError("mcpToken must be a string")
        mcp_token = raw_mcp_token.strip() if isinstance(raw_mcp_token, str) else ""

        raw_ext_cmd = _cfg_raw("externalMcpCommand", "GITLAB_EXTERNAL_MCP_COMMAND", config=config)
        external_mcp_command = validate_cli_command(raw_ext_cmd, "externalMcpCommand")

        raw_ext_args = _cfg_raw("externalMcpArgs", "GITLAB_EXTERNAL_MCP_ARGS", config=config)
        if raw_ext_args is not None:
            parsed_args = parse_cli_args(raw_ext_args, "externalMcpArgs")
            if isinstance(raw_ext_args, str):
                external_mcp_args = raw_ext_args.strip()
            else:
                external_mcp_args = json.dumps(parsed_args, ensure_ascii=False) if parsed_args else ""
        else:
            external_mcp_args = ""

        raw_toolsets = _cfg_raw("externalMcpToolsets", "GITLAB_EXTERNAL_MCP_TOOLSETS", config=config)
        if raw_toolsets is not None and not isinstance(raw_toolsets, str):
            raise ValueError("externalMcpToolsets must be a string")
        external_mcp_toolsets = (
            raw_toolsets.strip()
            if isinstance(raw_toolsets, str) and raw_toolsets.strip()
            else DEFAULT_EXTERNAL_MCP_TOOLSETS
        )

        raw_deny = _cfg_raw(
            "externalMcpDeniedToolsRegex",
            "GITLAB_EXTERNAL_MCP_DENIED_TOOLS_REGEX",
            config=config,
        )
        if raw_deny is not None and not isinstance(raw_deny, str):
            raise ValueError("externalMcpDeniedToolsRegex must be a string")
        external_mcp_denied_tools_regex = raw_deny.strip() if isinstance(raw_deny, str) else ""
        if external_mcp_denied_tools_regex:
            try:
                re.compile(external_mcp_denied_tools_regex)
            except re.error as exc:
                raise ValueError(f"Invalid externalMcpDeniedToolsRegex: {exc}") from exc

        return cls(
            base_url=base_url,
            token=token,
            projects=projects,
            watch_todos=cfg_bool("watchTodos", "GITLAB_WATCH_TODOS", True, config=config),
            watch_comments=cfg_bool("watchComments", "GITLAB_WATCH_COMMENTS", True, config=config),
            watch_pipelines=cfg_bool("watchPipelines", "GITLAB_WATCH_PIPELINES", True, config=config),
            poll_interval_sec=cfg_clamped_int(
                "pollIntervalSec",
                "GITLAB_POLL_INTERVAL_SEC",
                DEFAULT_POLL_INTERVAL_SEC,
                MIN_POLL_INTERVAL_SEC,
                MAX_POLL_INTERVAL_SEC,
                config=config,
            ),
            max_items_per_poll=cfg_clamped_int(
                "maxItemsPerPoll",
                "GITLAB_MAX_ITEMS_PER_POLL",
                DEFAULT_MAX_ITEMS_PER_POLL,
                MIN_ITEMS_PER_POLL,
                MAX_ITEMS_PER_POLL,
                config=config,
            ),
            ca_bundle_path=cfg_str("caBundlePath", "GITLAB_CA_BUNDLE_PATH", "", config=config),
            mcp_mode=mcp_mode,
            mcp_token=mcp_token,
            external_mcp_command=external_mcp_command,
            external_mcp_args=external_mcp_args,
            external_mcp_toolsets=external_mcp_toolsets,
            external_mcp_denied_tools_regex=external_mcp_denied_tools_regex,
        )


# ---------- GitLab REST v4 HTTP Client ----------


class GitLabHttpError(RuntimeError):
    def __init__(
        self,
        status_code: int,
        message: str,
        *,
        retry_after_sec: Optional[int] = None,
        body: str = "",
        headers: Optional[Dict[str, str]] = None,
    ) -> None:
        self.status_code = status_code
        self.retry_after_sec = retry_after_sec
        self.body = body
        self.headers = headers or {}
        super().__init__(message)


@dataclass
class GitLabResponse:
    status: int
    data: Any
    headers: Dict[str, str]


@dataclass
class GitLabRawResponse:
    status: int
    data: bytes
    headers: Dict[str, str]
    total_bytes: int
    hit_download_cap: bool = False
    range_start: int = 0


_CONTENT_RANGE_RE = re.compile(
    r"\Abytes\s+(?:(\d+)-(\d+)|\*)/(\d+|\*)\Z",
    re.IGNORECASE,
)


def _parse_content_range(header_val: Optional[str]) -> Tuple[Optional[int], Optional[int], Optional[int]]:
    """Parse HTTP Content-Range into (start, end, total), using None for unknown/wildcard parts."""
    raw = str(header_val or "").strip()
    if not raw:
        return None, None, None
    m = _CONTENT_RANGE_RE.match(raw)
    if not m:
        return None, None, None
    s_str, e_str, t_str = m.groups()
    start = int(s_str) if s_str is not None else None
    end = int(e_str) if e_str is not None else None
    total = int(t_str) if t_str != "*" else None
    return start, end, total


def _slice_utf8_tail(
    raw: bytes,
    max_bytes: int,
    *,
    head_clipped: bool = False,
    end_clipped: bool = False,
) -> Tuple[str, int, bool]:
    """Slice at most `max_bytes` from the tail of `raw` without splitting UTF-8 code points."""
    sliced_head = len(raw) > max_bytes
    truncated = head_clipped or end_clipped or sliced_head
    tail = raw[-max_bytes:] if sliced_head else raw
    if (sliced_head or head_clipped) and tail:
        start = 0
        n = len(tail)
        while start < n and (tail[start] & 0xC0) == 0x80:
            start += 1
        if start:
            tail = tail[start:]
    if end_clipped and tail:
        end_idx = len(tail)
        last_start = end_idx - 1
        while last_start >= max(0, end_idx - 4) and (tail[last_start] & 0xC0) == 0x80:
            last_start -= 1
        if last_start >= 0:
            lead = tail[last_start]
            expected = (
                1
                if lead < 0x80
                else (
                    2
                    if (lead & 0xE0) == 0xC0
                    else (3 if (lead & 0xF0) == 0xE0 else (4 if (lead & 0xF8) == 0xF0 else 1))
                )
            )
            if end_idx - last_start < expected:
                tail = tail[:last_start]
    text = tail.decode("utf-8", errors="replace")
    return text, len(tail), truncated


class GitLabClient:
    """Async GitLab REST v4 client built strictly on Python stdlib."""

    def __init__(self, config_override: Optional[Dict[str, Any]] = None) -> None:
        self._config_override = config_override

    def load_config(self) -> GitLabConfig:
        return GitLabConfig.from_dict(self._config_override)

    def _api_root(self, cfg: GitLabConfig) -> str:
        return f"{cfg.base_url}/api/v4"

    def _http_sync(
        self,
        cfg: GitLabConfig,
        method: str,
        path: str,
        *,
        query: Optional[Dict[str, Any]] = None,
        body: Optional[Dict[str, Any]] = None,
        extra_headers: Optional[Dict[str, str]] = None,
        timeout: float = DEFAULT_HTTP_TIMEOUT_SEC,
        allow_304: bool = False,
    ) -> GitLabResponse:
        if not cfg.token:
            raise ValueError("GitLab access token is not configured")
        api_path = path if path.startswith("/") else f"/{path}"
        url = f"{self._api_root(cfg)}{api_path}"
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
                url = f"{url}?{urllib.parse.urlencode(pairs)}"

        headers: Dict[str, str] = {
            "PRIVATE-TOKEN": cfg.token,
            "Accept": "application/json",
            "User-Agent": USER_AGENT,
        }
        if extra_headers:
            headers.update(extra_headers)
        raw_body: Optional[bytes] = None
        if body is not None:
            raw_body = json.dumps(body, ensure_ascii=False).encode("utf-8")
            headers["Content-Type"] = "application/json; charset=utf-8"

        req = urllib.request.Request(url, data=raw_body, headers=headers, method=method.upper())
        opener = _get_no_redirect_opener(cfg.ca_bundle_path or None)
        tokens_to_redact = cfg.secrets()
        try:
            with opener.open(req, timeout=timeout) as resp:
                resp_headers = {k.lower(): v for k, v in resp.headers.items()}
                cl_hdr = resp_headers.get("content-length")
                if cl_hdr is not None:
                    try:
                        if int(cl_hdr.strip()) > MAX_HTTP_RESPONSE_BYTES:
                            raise ValueError(
                                f"GitLab response Content-Length exceeds {MAX_HTTP_RESPONSE_BYTES} bytes"
                            )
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
                        raise ValueError(f"GitLab response exceeds {MAX_HTTP_RESPONSE_BYTES} bytes")
                    chunks.append(chunk)
                raw = b"".join(chunks)
                if resp.status == 204 or not raw:
                    return GitLabResponse(status=resp.status, data=None, headers=resp_headers)
                try:
                    parsed = json.loads(raw.decode("utf-8"))
                except Exception as exc:
                    raise RuntimeError(
                        f"GitLab API returned invalid JSON (HTTP {resp.status}) for {redact_url_query(url)}"
                    ) from exc
                return GitLabResponse(status=resp.status, data=parsed, headers=resp_headers)
        except urllib.error.HTTPError as exc:
            try:
                err_headers = {k.lower(): v for k, v in (exc.headers.items() if exc.headers else [])}
                if exc.code == 304 and allow_304:
                    return GitLabResponse(status=304, data=None, headers=err_headers)
                err_raw = ""
                try:
                    if exc.fp is not None:
                        err_raw = exc.fp.read(4096).decode("utf-8", errors="replace")
                except Exception:
                    err_raw = ""
                detail = _extract_gitlab_error_message(err_raw) or str(exc.reason or "")
                safe_detail = redact_sensitive(detail, tokens_to_redact)[:300]
                retry_after = parse_retry_after(err_headers) if exc.code in (429, 503) else None
                msg = f"GitLab HTTP {exc.code}: {safe_detail}" if safe_detail else f"GitLab HTTP {exc.code}"
                raise GitLabHttpError(
                    exc.code,
                    msg,
                    retry_after_sec=retry_after,
                    body=redact_sensitive(err_raw, tokens_to_redact)[:1000],
                    headers=err_headers,
                ) from exc
            finally:
                with contextlib.suppress(Exception):
                    exc.close()
        except urllib.error.URLError as exc:
            reason = redact_sensitive(str(exc.reason or exc), tokens_to_redact)
            raise ConnectionError(f"Unable to reach GitLab API ({redact_url_query(url)}): {reason}") from exc

    async def request(
        self,
        method: str,
        path: str,
        *,
        query: Optional[Dict[str, Any]] = None,
        body: Optional[Dict[str, Any]] = None,
        extra_headers: Optional[Dict[str, str]] = None,
        timeout: float = DEFAULT_HTTP_TIMEOUT_SEC,
        allow_304: bool = False,
        max_retries_429: int = 2,
        max_retry_wait_sec: float = 30.0,
    ) -> GitLabResponse:
        cfg = self.load_config()
        attempt = 0
        while True:
            try:
                return await asyncio.to_thread(
                    self._http_sync,
                    cfg,
                    method,
                    path,
                    query=query,
                    body=body,
                    extra_headers=extra_headers,
                    timeout=timeout,
                    allow_304=allow_304,
                )
            except GitLabHttpError as exc:
                if exc.status_code == 429 and attempt < max_retries_429:
                    wait_sec = float(
                        exc.retry_after_sec
                        if exc.retry_after_sec is not None
                        else min(max_retry_wait_sec, 2 ** attempt)
                    )
                    if wait_sec <= max_retry_wait_sec:
                        attempt += 1
                        await asyncio.sleep(wait_sec)
                        continue
                raise

    async def get_json(
        self,
        path: str,
        *,
        query: Optional[Dict[str, Any]] = None,
        extra_headers: Optional[Dict[str, str]] = None,
        allow_304: bool = False,
        max_retries_429: int = 2,
    ) -> GitLabResponse:
        return await self.request(
            "GET",
            path,
            query=query,
            extra_headers=extra_headers,
            allow_304=allow_304,
            max_retries_429=max_retries_429,
        )

    async def post_json(
        self,
        path: str,
        body: Dict[str, Any],
        *,
        max_retries_429: int = 0,
    ) -> GitLabResponse:
        return await self.request("POST", path, body=body, max_retries_429=max_retries_429)

    def _http_raw_sync(
        self,
        cfg: GitLabConfig,
        path: str,
        *,
        query: Optional[Dict[str, Any]] = None,
        extra_headers: Optional[Dict[str, str]] = None,
        timeout: float = DEFAULT_HTTP_TIMEOUT_SEC,
        max_download_bytes: int = MAX_JOB_TRACE_DOWNLOAD_BYTES,
    ) -> GitLabRawResponse:
        if not cfg.token:
            raise ValueError("GitLab access token is not configured")
        api_path = path if path.startswith("/") else f"/{path}"
        url = f"{self._api_root(cfg)}{api_path}"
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
                url = f"{url}?{urllib.parse.urlencode(pairs)}"

        headers: Dict[str, str] = {
            "PRIVATE-TOKEN": cfg.token,
            "Accept": "text/plain, */*",
            "User-Agent": USER_AGENT,
        }
        if extra_headers:
            headers.update(extra_headers)

        req = urllib.request.Request(url, headers=headers, method="GET")
        opener = _get_no_redirect_opener(cfg.ca_bundle_path or None)
        tokens_to_redact = cfg.secrets()
        cap = max(1024, int(max_download_bytes))
        try:
            with opener.open(req, timeout=timeout) as resp:
                resp_headers = {k.lower(): v for k, v in resp.headers.items()}
                cl_int: Optional[int] = None
                cl_hdr = resp_headers.get("content-length")
                if cl_hdr is not None:
                    with contextlib.suppress(ValueError):
                        parsed_cl = int(cl_hdr.strip())
                        if parsed_cl >= 0:
                            cl_int = parsed_cl
                chunks: List[bytes] = []
                downloaded = 0
                hit_cap = False
                while True:
                    remaining = (cap - downloaded) + 1
                    chunk = resp.read(min(65536, remaining))
                    if not chunk:
                        break
                    if downloaded + len(chunk) > cap:
                        keep = cap - downloaded
                        if keep > 0:
                            chunks.append(chunk[:keep])
                            downloaded += keep
                        hit_cap = True
                        break
                    chunks.append(chunk)
                    downloaded += len(chunk)
                raw = b"".join(chunks)
                range_start = 0
                total_bytes = max(downloaded, cl_int) if cl_int is not None else downloaded
                if resp.status == 206:
                    cr_start, _cr_end, cr_total = _parse_content_range(resp_headers.get("content-range"))
                    if cr_start is not None:
                        range_start = cr_start
                    if cr_total is not None:
                        total_bytes = max(downloaded, cr_total)
                return GitLabRawResponse(
                    status=resp.status,
                    data=raw,
                    headers=resp_headers,
                    total_bytes=total_bytes,
                    hit_download_cap=hit_cap,
                    range_start=range_start,
                )
        except urllib.error.HTTPError as exc:
            try:
                err_headers = {k.lower(): v for k, v in (exc.headers.items() if exc.headers else [])}
                err_raw = ""
                try:
                    if exc.fp is not None:
                        err_raw = exc.fp.read(4096).decode("utf-8", errors="replace")
                except Exception:
                    err_raw = ""
                detail = _extract_gitlab_error_message(err_raw) or str(exc.reason or "")
                safe_detail = redact_sensitive(detail, tokens_to_redact)[:300]
                retry_after = parse_retry_after(err_headers) if exc.code in (429, 503) else None
                msg = f"GitLab HTTP {exc.code}: {safe_detail}" if safe_detail else f"GitLab HTTP {exc.code}"
                raise GitLabHttpError(
                    exc.code,
                    msg,
                    retry_after_sec=retry_after,
                    body=redact_sensitive(err_raw, tokens_to_redact)[:1000],
                    headers=err_headers,
                ) from exc
            finally:
                with contextlib.suppress(Exception):
                    exc.close()
        except urllib.error.URLError as exc:
            reason = redact_sensitive(str(exc.reason or exc), tokens_to_redact)
            raise ConnectionError(f"Unable to reach GitLab API ({redact_url_query(url)}): {reason}") from exc

    async def get_raw(
        self,
        path: str,
        *,
        query: Optional[Dict[str, Any]] = None,
        extra_headers: Optional[Dict[str, str]] = None,
        timeout: float = DEFAULT_HTTP_TIMEOUT_SEC,
        max_download_bytes: int = MAX_JOB_TRACE_DOWNLOAD_BYTES,
        max_retries_429: int = 2,
        max_retry_wait_sec: float = 30.0,
    ) -> GitLabRawResponse:
        cfg = self.load_config()
        attempt = 0
        while True:
            try:
                return await asyncio.to_thread(
                    self._http_raw_sync,
                    cfg,
                    path,
                    query=query,
                    extra_headers=extra_headers,
                    timeout=timeout,
                    max_download_bytes=max_download_bytes,
                )
            except GitLabHttpError as exc:
                if exc.status_code == 429 and attempt < max_retries_429:
                    wait_sec = float(
                        exc.retry_after_sec
                        if exc.retry_after_sec is not None
                        else min(max_retry_wait_sec, 2 ** attempt)
                    )
                    if wait_sec <= max_retry_wait_sec:
                        attempt += 1
                        await asyncio.sleep(wait_sec)
                        continue
                raise


def _extract_gitlab_error_message(raw_body: str) -> str:
    text = (raw_body or "").strip()
    if not text:
        return ""
    try:
        parsed = json.loads(text)
    except Exception:
        return text[:300]
    if isinstance(parsed, dict):
        for key in ("message", "error_description", "error"):
            val = parsed.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
            if isinstance(val, (dict, list)) and val:
                return json.dumps(val, ensure_ascii=False)[:300]
    return text[:300]


# ---------- Bounded LRU Poll State (< 32 KiB) ----------


class PollState:
    """Bounded, LRU-trimmed cursor and deduplication state persisted in YCP `kv`.

    Guarantees serialized UTF-8 byte length stays strictly below `max_bytes` (default 28 KiB,
    well under 32 KiB and YCP's 64 KiB `kv/set` hard cap).
    """

    def __init__(self, *, max_bytes: int = MAX_KV_STATE_BYTES) -> None:
        self.max_bytes = max(1024, min(32 * 1024 - 1, int(max_bytes)))
        self.todos_initialized: bool = False
        self.updated_after: "OrderedDict[str, str]" = OrderedDict()
        self.baseline_at: "OrderedDict[str, str]" = OrderedDict()
        self.boundary_ids: "OrderedDict[str, List[int]]" = OrderedDict()
        self.seen_todo_ids: "OrderedDict[str, None]" = OrderedDict()
        self.seen_note_ids: "OrderedDict[str, None]" = OrderedDict()
        self.seen_pipeline_ids: "OrderedDict[str, None]" = OrderedDict()
        self.etags: "OrderedDict[str, str]" = OrderedDict()
        self.dirty: bool = False

    @staticmethod
    def _touch_set(od: "OrderedDict[str, None]", key: str, limit: int) -> None:
        k = str(key)
        if not k:
            return
        if k in od:
            od.move_to_end(k)
        else:
            od[k] = None
            while len(od) > limit:
                od.popitem(last=False)

    @staticmethod
    def _touch_map(od: "OrderedDict[str, Any]", key: str, value: Any, limit: int) -> None:
        k = str(key)
        if not k:
            return
        od[k] = value
        od.move_to_end(k)
        while len(od) > limit:
            od.popitem(last=False)

    def mark_todo_seen(self, todo_id: Any) -> None:
        self._touch_set(self.seen_todo_ids, str(todo_id), MAX_SEEN_TODOS)
        self.dirty = True

    def is_todo_seen(self, todo_id: Any) -> bool:
        k = str(todo_id)
        if k in self.seen_todo_ids:
            self.seen_todo_ids.move_to_end(k)
            return True
        return False

    def mark_note_seen(self, note_key: str) -> None:
        self._touch_set(self.seen_note_ids, note_key, MAX_SEEN_NOTES)
        self.dirty = True

    def is_note_seen(self, note_key: str) -> bool:
        if note_key in self.seen_note_ids:
            self.seen_note_ids.move_to_end(note_key)
            return True
        return False

    def mark_pipeline_seen(self, pipeline_key: str) -> None:
        self._touch_set(self.seen_pipeline_ids, pipeline_key, MAX_SEEN_PIPELINES)
        self.dirty = True

    def is_pipeline_seen(self, pipeline_key: str) -> bool:
        if pipeline_key in self.seen_pipeline_ids:
            self.seen_pipeline_ids.move_to_end(pipeline_key)
            return True
        return False

    def set_cursor(
        self,
        cursor_key: str,
        updated_after_iso: str,
        *,
        boundary_ids: Optional[List[int]] = None,
        set_baseline_if_missing: bool = False,
    ) -> None:
        self._touch_map(self.updated_after, cursor_key, updated_after_iso, MAX_CURSORS)
        if set_baseline_if_missing and cursor_key not in self.baseline_at:
            self._touch_map(self.baseline_at, cursor_key, updated_after_iso, MAX_CURSORS)
        if boundary_ids is not None:
            trimmed = list(dict.fromkeys(int(i) for i in boundary_ids))[-MAX_BOUNDARY_IDS_PER_CURSOR:]
            self._touch_map(self.boundary_ids, cursor_key, trimmed, MAX_CURSORS)
        self.dirty = True

    def set_etag(self, key: str, etag: str) -> None:
        val = etag.strip()
        if not val or len(val) > MAX_ETAG_LEN:
            return
        if self.etags.get(key) == val:
            self.etags.move_to_end(key)
            return
        self._touch_map(self.etags, key, val, MAX_ETAGS)
        self.dirty = True

    def clear_cursor(self, cursor_key: str) -> None:
        changed = False
        if cursor_key in self.updated_after:
            del self.updated_after[cursor_key]
            changed = True
        if cursor_key in self.baseline_at:
            del self.baseline_at[cursor_key]
            changed = True
        if cursor_key in self.boundary_ids:
            del self.boundary_ids[cursor_key]
            changed = True
        if changed:
            self.dirty = True

    def clear_project_cursors(self, project: str) -> None:
        proj_path = normalize_project_ref(project)
        for prefix in ("mr", "issue", "pipeline"):
            self.clear_cursor(f"{prefix}:{proj_path}")

    def _to_payload(self) -> Dict[str, Any]:
        return {
            "v": 1,
            "todos_initialized": self.todos_initialized,
            "updated_after": list(self.updated_after.items()),
            "baseline_at": list(self.baseline_at.items()),
            "boundary_ids": list(self.boundary_ids.items()),
            "seen_todo_ids": list(self.seen_todo_ids.keys()),
            "seen_note_ids": list(self.seen_note_ids.keys()),
            "seen_pipeline_ids": list(self.seen_pipeline_ids.keys()),
            "etags": list(self.etags.items()),
        }

    def _trim_step(self) -> bool:
        """Evict oldest LRU items fairly across buckets so recent dedup IDs survive under pressure."""
        # 1. ETags are pure bandwidth cache; evict stale ETags first.
        if self.etags:
            drop = max(1, len(self.etags) // 2)
            for _ in range(drop):
                if not self.etags:
                    break
                self.etags.popitem(last=False)
            return True

        # 2. Trim oversized per-cursor boundary lists before dropping dedup state.
        trimmed_boundaries = False
        for k, ids in list(self.boundary_ids.items()):
            if len(ids) > 8:
                self.boundary_ids[k] = ids[-8:]
                trimmed_boundaries = True
        if trimmed_boundaries:
            return True

        # 3. Proportionally trim whichever bucket is largest above a small protection floor,
        #    so no single huge bucket wipes out all recent seen_* dedup IDs.
        candidates: List[Tuple[int, "OrderedDict[str, Any]", int]] = [
            (len(self.seen_note_ids), self.seen_note_ids, 20),
            (len(self.seen_todo_ids), self.seen_todo_ids, 20),
            (len(self.seen_pipeline_ids), self.seen_pipeline_ids, 20),
            (len(self.boundary_ids), self.boundary_ids, 8),
            (len(self.baseline_at), self.baseline_at, 8),
            (len(self.updated_after), self.updated_after, 8),
        ]
        above_floor = [(sz, b, fl) for sz, b, fl in candidates if sz > fl]
        if above_floor:
            sz, bucket, floor = max(above_floor, key=lambda item: item[0])
            drop = max(1, (sz - floor) // 2)
            for _ in range(drop):
                if len(bucket) <= floor:
                    break
                bucket.popitem(last=False)
            return True

        # 4. Last resort (extreme key sizes): evict oldest entry from the largest non-empty bucket.
        non_empty = [(len(b), b) for _, b, _ in candidates if b]
        if non_empty:
            _, bucket = max(non_empty, key=lambda item: item[0])
            bucket.popitem(last=False)
            return True
        return False

    def to_json(self) -> str:
        """Serialize state to compact JSON strictly bounded within `self.max_bytes` UTF-8 bytes."""
        while True:
            raw = json.dumps(self._to_payload(), ensure_ascii=False, separators=(",", ":"))
            if len(raw.encode("utf-8")) <= self.max_bytes:
                return raw
            if not self._trim_step():
                return raw

    @classmethod
    def from_json(cls, raw: Optional[str], *, max_bytes: int = MAX_KV_STATE_BYTES) -> "PollState":
        state = cls(max_bytes=max_bytes)
        if not raw or not isinstance(raw, str):
            return state
        try:
            obj = json.loads(raw)
        except Exception:
            return state
        if not isinstance(obj, dict):
            return state

        state.todos_initialized = bool(obj.get("todos_initialized", False))

        def _load_str_map(src: Any, target: "OrderedDict[str, str]", limit: int) -> None:
            pairs = src.items() if isinstance(src, dict) else (src if isinstance(src, list) else [])
            for item in pairs:
                if isinstance(item, (list, tuple)) and len(item) == 2:
                    k, v = str(item[0]), str(item[1])
                    if k and v:
                        cls._touch_map(target, k, v, limit)

        _load_str_map(obj.get("updated_after"), state.updated_after, MAX_CURSORS)
        _load_str_map(obj.get("baseline_at"), state.baseline_at, MAX_CURSORS)
        _load_str_map(obj.get("etags"), state.etags, MAX_ETAGS)

        raw_bounds = obj.get("boundary_ids")
        bound_pairs = (
            raw_bounds.items()
            if isinstance(raw_bounds, dict)
            else (raw_bounds if isinstance(raw_bounds, list) else [])
        )
        for item in bound_pairs:
            if isinstance(item, (list, tuple)) and len(item) == 2 and isinstance(item[1], list):
                ids: List[int] = []
                for x in item[1]:
                    try:
                        ids.append(int(x))
                    except (TypeError, ValueError):
                        pass
                cls._touch_map(
                    state.boundary_ids,
                    str(item[0]),
                    ids[-MAX_BOUNDARY_IDS_PER_CURSOR:],
                    MAX_CURSORS,
                )

        for src, target, limit in (
            (obj.get("seen_todo_ids"), state.seen_todo_ids, MAX_SEEN_TODOS),
            (obj.get("seen_note_ids"), state.seen_note_ids, MAX_SEEN_NOTES),
            (obj.get("seen_pipeline_ids"), state.seen_pipeline_ids, MAX_SEEN_PIPELINES),
        ):
            if isinstance(src, list):
                for entry in src:
                    cls._touch_set(target, str(entry), limit)

        state.dirty = False
        return state


# ---------- Anti-N+1 Poller ----------


class GitLabPoller:
    """Polls GitLab Todos, recently updated MR/Issue notes, and failed Pipelines."""

    def __init__(self, connector: YcpConnector, client: GitLabClient) -> None:
        self.connector = connector
        self.client = client
        self.state = PollState()
        self.self_user_id: Optional[int] = None
        self.self_username: str = ""
        self._state_loaded: bool = False
        self.watch_rules_override: Optional[WatchRules] = None
        self._watch_rules_loaded: bool = False

    async def load_identity(self) -> Dict[str, Any]:
        resp = await self.client.get_json("/user")
        user = resp.data if isinstance(resp.data, dict) else {}
        uid = user.get("id")
        try:
            self.self_user_id = int(uid) if uid is not None else None
        except (TypeError, ValueError):
            self.self_user_id = None
        self.self_username = str(user.get("username") or "").strip()
        return user

    async def load_state(self) -> None:
        raw_secrets = _raw_secrets_from_cfg(self.client._config_override)
        try:
            raw = await self.connector.kv_get(KV_STATE_KEY)
        except Exception as exc:
            sys.stderr.write(
                f"[gitlab] warning: failed to load kv state: {redact_sensitive(str(exc), raw_secrets)}\n"
            )
            sys.stderr.flush()
            # Do NOT mark _state_loaded=True or reset self.state on transient KV errors,
            # otherwise subsequent saves would clobber persisted cursors and ETags.
            raise
        self.state = PollState.from_json(raw)
        self._state_loaded = True

    async def load_watch_rules(
        self,
        cfg: Optional[GitLabConfig] = None,
        *,
        force: bool = False,
    ) -> Optional[WatchRules]:
        resolved_cfg = cfg if cfg is not None else self.client.load_config()
        fallback = WatchRules.from_config(resolved_cfg)
        async with _get_watch_rules_lock():
            if self._watch_rules_loaded and not force:
                return self.watch_rules_override
            try:
                raw = await self.connector.kv_get(KV_WATCH_RULES_KEY)
            except Exception as exc:
                sys.stderr.write(
                    f"[gitlab] warning: failed to load kv watch rules: {redact_sensitive(str(exc), resolved_cfg.secrets())}\n"
                )
                sys.stderr.flush()
                # Keep _watch_rules_loaded=False (and preserve any prior override) so the next poll retries
                # without wiping dynamic project cursors during a transient KV hiccup.
                return self.watch_rules_override
            self.watch_rules_override = WatchRules.from_kv_json(raw, fallback)
            self._watch_rules_loaded = True
            return self.watch_rules_override

    def apply_watch_rules_override(self, rules: Optional[WatchRules]) -> None:
        self.watch_rules_override = rules
        self._watch_rules_loaded = True

    def effective_watch_rules(self, cfg: GitLabConfig) -> Tuple[WatchRules, str]:
        if self.watch_rules_override is not None:
            return self.watch_rules_override, "kv_override"
        return WatchRules.from_config(cfg), "config"

    def _prune_inactive_cursors(self, rules: WatchRules) -> None:
        """Clear cursors for projects/toggles no longer active so re-adding later re-baselines with 0 flood."""
        if not rules.watch_todos:
            if (
                self.state.todos_initialized
                or "todos" in self.state.updated_after
                or "todos" in self.state.baseline_at
                or "todos" in self.state.boundary_ids
                or "todos" in self.state.etags
            ):
                self.state.todos_initialized = False
                self.state.clear_cursor("todos")
                self.state.etags.pop("todos", None)
                self.state.dirty = True
        active_projects = set(rules.projects)
        all_keys = (
            set(self.state.updated_after.keys())
            | set(self.state.baseline_at.keys())
            | set(self.state.boundary_ids.keys())
        )
        for ckey in list(all_keys):
            if ckey == "todos":
                continue
            if ckey.startswith(("mr:", "issue:")):
                cproj = ckey.split(":", 1)[1]
                if (not rules.watch_comments) or (cproj not in active_projects):
                    self.state.clear_cursor(ckey)
            elif ckey.startswith("pipeline:"):
                cproj = ckey.split(":", 1)[1]
                if (not rules.watch_pipelines) or (cproj not in active_projects):
                    self.state.clear_cursor(ckey)

    async def save_state(self) -> None:
        if not self.state.dirty:
            return
        serialized = self.state.to_json()
        await self.connector.kv_set(KV_STATE_KEY, serialized)
        self.state.dirty = False

    def _is_self_author(self, author: Any) -> bool:
        if not isinstance(author, dict):
            return False
        aid = author.get("id")
        if self.self_user_id is not None and aid is not None:
            try:
                if int(aid) == self.self_user_id:
                    return True
            except (TypeError, ValueError):
                pass
        uname = str(author.get("username") or "").strip()
        if self.self_username and uname and uname.lower() == self.self_username.lower():
            return True
        return False

    def _mentions_self(self, text: str) -> bool:
        if not self.self_username or not text:
            return False
        pattern = rf"(?<!\w)@{re.escape(self.self_username)}(?!\w)"
        return re.search(pattern, text, re.IGNORECASE) is not None

    @staticmethod
    def _warn_isolated_http(cfg: GitLabConfig, scope_label: str, exc: GitLabHttpError) -> None:
        sys.stderr.write(
            f"[gitlab] warning: skipping {scope_label} due to HTTP {exc.status_code}: "
            f"{redact_sensitive(str(exc), cfg.secrets())}\n"
        )
        sys.stderr.flush()

    async def poll_once(self) -> Dict[str, int]:
        """Run one full incremental poll pass across Todos, MR/Issue comments, and failed Pipelines."""
        cfg = self.client.load_config()
        if not self._state_loaded:
            await self.load_state()
        if not self._watch_rules_loaded:
            await self.load_watch_rules(cfg)
        if self.self_user_id is None and not self.self_username:
            await self.load_identity()

        async with _get_watch_rules_lock():
            rules, _source = self.effective_watch_rules(cfg)
            watch_rules_loaded = self._watch_rules_loaded
            # Only prune inactive cursors when watch rules were successfully loaded; otherwise a transient
            # KV failure on startup would prematurely erase persisted dynamic-project cursors.
            if watch_rules_loaded:
                self._prune_inactive_cursors(rules)

        stats = {
            "todosEmitted": 0,
            "commentsEmitted": 0,
            "pipelinesEmitted": 0,
            "projectsWatched": len(rules.projects),
        }

        upstream_exc: Optional[BaseException] = None
        try:
            if rules.watch_todos:
                try:
                    stats["todosEmitted"] += await self._poll_todos(cfg)
                except GitLabHttpError as exc:
                    if exc.status_code in (401, 429):
                        raise
                    if exc.status_code in (403, 404):
                        self._warn_isolated_http(cfg, "todos", exc)
                    else:
                        raise

            for project in rules.projects:
                if rules.watch_comments:
                    for kind in ("mr", "issue"):
                        try:
                            stats["commentsEmitted"] += await self._poll_project_comments(
                                cfg, project, kind=kind
                            )
                        except GitLabHttpError as exc:
                            if exc.status_code in (401, 429):
                                raise
                            if exc.status_code in (403, 404):
                                self._warn_isolated_http(cfg, f"{project} ({kind}s)", exc)
                            else:
                                raise
                if rules.watch_pipelines:
                    try:
                        stats["pipelinesEmitted"] += await self._poll_project_pipelines(cfg, project)
                    except GitLabHttpError as exc:
                        if exc.status_code in (401, 429):
                            raise
                        if exc.status_code in (403, 404):
                            self._warn_isolated_http(cfg, f"{project} (pipelines)", exc)
                        else:
                            raise
            return stats
        except BaseException as exc:
            upstream_exc = exc
            raise
        finally:
            if upstream_exc is not None:
                try:
                    await self.save_state()
                except Exception as save_exc:
                    sys.stderr.write(
                        f"[gitlab] warning: failed to save kv state after poll error: "
                        f"{redact_sensitive(str(save_exc), cfg.secrets())}\n"
                    )
                    sys.stderr.flush()
            else:
                await self.save_state()

    async def _poll_todos(self, cfg: GitLabConfig) -> int:
        headers: Dict[str, str] = {}
        etag = self.state.etags.get("todos")
        if etag:
            headers["If-None-Match"] = etag

        resp = await self.client.get_json(
            "/todos",
            query={"state": "pending", "per_page": cfg.max_items_per_poll},
            extra_headers=headers,
            allow_304=True,
        )
        if resp.status == 304:
            return 0

        new_etag = resp.headers.get("etag")
        if new_etag:
            self.state.set_etag("todos", new_etag)

        todos = resp.data if isinstance(resp.data, list) else []
        if not self.state.todos_initialized:
            for todo in todos:
                if isinstance(todo, dict) and todo.get("id") is not None:
                    self.state.mark_todo_seen(todo["id"])
            baseline_ts = _extract_max_timestamp(todos, ("created_at",), resp.headers.get("date"))
            self.state.set_cursor("todos", baseline_ts, set_baseline_if_missing=True)
            self.state.todos_initialized = True
            self.state.dirty = True
            return 0

        todos_baseline_at = self.state.baseline_at.get("todos") or self.state.updated_after.get("todos")
        if "todos" in self.state.baseline_at:
            self.state.baseline_at.move_to_end("todos")
        if "todos" in self.state.updated_after:
            self.state.updated_after.move_to_end("todos")

        emitted = 0
        for todo in reversed(todos):
            if not isinstance(todo, dict):
                continue
            tid = todo.get("id")
            if tid is None:
                continue
            tid_str = str(tid)
            if self.state.is_todo_seen(tid_str):
                continue
            created_at = str(todo.get("created_at") or "").strip()
            if todos_baseline_at and created_at:
                cmp_base = compare_iso(created_at, todos_baseline_at)
                if cmp_base is not None and cmp_base <= 0:
                    self.state.mark_todo_seen(tid_str)
                    continue

            action_name = str(todo.get("action_name") or "todo").strip()
            target_type = str(todo.get("target_type") or "").strip()
            target = todo.get("target") if isinstance(todo.get("target"), dict) else {}
            project_obj = todo.get("project") if isinstance(todo.get("project"), dict) else {}
            raw_proj = str(
                project_obj.get("path_with_namespace") or project_obj.get("id") or ""
            ).strip()

            project_path = ""
            project_enc = "global"
            if raw_proj:
                try:
                    project_path = normalize_project_ref(raw_proj)
                    project_enc = encode_project(project_path)
                except ValueError:
                    project_path = raw_proj

            target_iid = target.get("iid")
            target_kind = "todo"
            channel_type = "system"
            if target_type == "MergeRequest" and project_path and target_iid is not None:
                thread_id, project_path, project_enc = make_thread_id(project_path, "mr", target_iid)
                target_kind = "mr"
                channel_type = "ticket"
            elif target_type in ("Issue", "WorkItem", "Incident") and project_path and target_iid is not None:
                thread_id, project_path, project_enc = make_thread_id(project_path, "issue", target_iid)
                target_kind = "issue"
                channel_type = "ticket"
            elif target_type == "Commit" and project_path and target.get("id"):
                try:
                    thread_id, project_path, project_enc = make_thread_id(
                        project_path, "commit", str(target["id"])
                    )
                    target_kind = "commit"
                    channel_type = "ticket"
                except ValueError:
                    thread_id = f"gitlab:{project_enc}:todo:{tid_str}"
            else:
                thread_id = f"gitlab:{project_enc}:todo:{tid_str}"

            author = todo.get("author") if isinstance(todo.get("author"), dict) else {}
            sender_id = str(author.get("username") or author.get("id") or "gitlab")
            sender_name = str(author.get("name") or author.get("username") or "GitLab")
            sender_role = "system" if action_name == "build_failed" else "user"

            title = str(target.get("title") or "").strip()
            body = str(todo.get("body") or "").strip()
            ref_badge = ""
            if target_kind == "mr" and target_iid is not None:
                ref_badge = f" !{target_iid}"
            elif target_kind == "issue" and target_iid is not None:
                ref_badge = f" #{target_iid}"
            header = f"[GitLab Todo: {action_name}] {project_path or 'GitLab'}{ref_badge}"
            if title:
                header = f"{header} {title}"
            text = f"{header}\n{body}".strip() if body and body != title else header

            is_high = action_name == "build_failed"
            safe_action = EVENT_ACTION_RE.sub("_", action_name.lower()).strip("_") or "item"
            meta: Dict[str, Any] = {
                "kind": "todo",
                "todoId": tid_str,
                "actionName": action_name,
                "targetType": target_type,
                "targetKind": target_kind,
                "project": project_path,
                "projectEncoded": project_enc,
            }
            if target_iid is not None:
                meta["targetIid"] = target_iid
                if target_kind == "mr":
                    meta["mrIid"] = target_iid
                elif target_kind == "issue":
                    meta["issueIid"] = target_iid
            if is_high:
                meta["severity"] = "high"

            await self.connector.push_event(
                event_id=f"gitlab:todo:{tid_str}",
                event_type=f"gitlab.todo.{safe_action}",
                thread_id=thread_id,
                channel_id=project_path or "gitlab",
                channel_type=channel_type,
                channel_name=f"{project_path}{ref_badge}".strip() or "GitLab Todos",
                is_thread_scoped=True,
                sender_id=sender_id,
                sender_name=sender_name,
                sender_role=sender_role,
                addressed=True,
                priority="high" if is_high else "normal",
                text=text,
                url=str(todo.get("target_url") or "") or None,
                meta=meta,
                occurred_at=parse_iso_ms(created_at),
            )
            self.state.mark_todo_seen(tid_str)
            emitted += 1

        return emitted

    async def _poll_project_comments(self, cfg: GitLabConfig, project: str, *, kind: str) -> int:
        proj_path = normalize_project_ref(project)
        proj_enc = encode_project(proj_path)
        resource = "merge_requests" if kind == "mr" else "issues"
        cursor_key = f"{kind}:{proj_path}"
        prev_cursor = self.state.updated_after.get(cursor_key)

        prev_boundary = set(self.state.boundary_ids.get(cursor_key) or [])
        fetch_per_page = (
            min(MAX_ITEMS_PER_POLL, cfg.max_items_per_poll + len(prev_boundary))
            if prev_cursor
            else cfg.max_items_per_poll
        )
        query: Dict[str, Any] = {
            "order_by": "updated_at",
            "sort": "asc" if prev_cursor else "desc",
            "per_page": fetch_per_page,
        }
        if prev_cursor:
            query["updated_after"] = prev_cursor

        resp = await self.client.get_json(f"/projects/{proj_enc}/{resource}", query=query)
        items = resp.data if isinstance(resp.data, list) else []

        # First startup baseline: record timestamps without fetching /notes or flooding history.
        if not prev_cursor:
            max_ts, boundary = _extract_max_updated_and_boundary(items, resp.headers.get("date"))
            self.state.set_cursor(
                cursor_key,
                max_ts,
                boundary_ids=boundary,
                set_baseline_if_missing=True,
            )
            return 0

        baseline_ts = self.state.baseline_at.get(cursor_key) or prev_cursor
        note_floor_ts = _compute_note_floor_iso(baseline_ts, prev_cursor)
        changed_items: List[Dict[str, Any]] = []
        for item in items:
            if not isinstance(item, dict):
                continue
            iid = item.get("iid")
            upd = str(item.get("updated_at") or "").strip()
            if iid is None or not upd:
                continue
            try:
                iid_int = int(iid)
            except (TypeError, ValueError):
                continue
            cmp_val = compare_iso(upd, prev_cursor)
            if cmp_val is None:
                continue
            if cmp_val < 0:
                continue
            if cmp_val == 0 and iid_int in prev_boundary:
                continue
            changed_items.append(item)
            if len(changed_items) >= cfg.max_items_per_poll:
                break

        if not changed_items:
            return 0

        emitted = 0
        # Track the newest updated_at & boundary IIDs across processed items.
        new_max_ts = prev_cursor
        new_boundary: List[int] = list(prev_boundary)

        # Incremental queries use sort="asc", so iterate forward for chronological processing.
        for item in changed_items:
            iid_int = int(item["iid"])
            upd = str(item.get("updated_at") or "").strip()
            title = str(item.get("title") or "").strip()
            web_url = str(item.get("web_url") or "").strip()

            notes_resp = await self.client.get_json(
                f"/projects/{proj_enc}/{resource}/{iid_int}/notes",
                query={
                    "order_by": "created_at",
                    "sort": "desc",
                    "per_page": cfg.max_items_per_poll,
                },
            )
            notes = notes_resp.data if isinstance(notes_resp.data, list) else []

            for note in reversed(notes):
                if not isinstance(note, dict):
                    continue
                note_id = note.get("id")
                if note_id is None:
                    continue
                if bool(note.get("system")):
                    continue
                author = note.get("author") if isinstance(note.get("author"), dict) else {}
                if self._is_self_author(author):
                    continue
                note_key = f"{kind}:{proj_enc}:{iid_int}:{note_id}"
                if self.state.is_note_seen(note_key):
                    continue
                created_at = str(note.get("created_at") or "").strip()
                if note_floor_ts and created_at:
                    cmp_floor = compare_iso(created_at, note_floor_ts)
                    if cmp_floor is not None and cmp_floor <= 0:
                        self.state.mark_note_seen(note_key)
                        continue

                body = str(note.get("body") or "").strip()
                disc_id = _extract_discussion_id(note)
                thread_id, _, _ = make_thread_id(proj_path, kind, iid_int)
                ref_sym = "!" if kind == "mr" else "#"
                header = f"[{proj_path} {ref_sym}{iid_int}: {title}]" if title else f"[{proj_path} {ref_sym}{iid_int}]"
                text = f"{header}\n{body}" if body else header

                meta: Dict[str, Any] = {
                    "kind": f"{kind}_note",
                    "project": proj_path,
                    "projectEncoded": proj_enc,
                    "noteId": str(note_id),
                    "title": title,
                }
                if kind == "mr":
                    meta["mrIid"] = iid_int
                else:
                    meta["issueIid"] = iid_int
                if disc_id:
                    meta["discussion_id"] = disc_id

                note_url = f"{web_url}#note_{note_id}" if web_url else None
                sender_id = str(author.get("username") or author.get("id") or "unknown")
                sender_name = str(author.get("name") or author.get("username") or sender_id)

                await self.connector.push_event(
                    event_id=f"gitlab:{kind}_note:{proj_enc}:{iid_int}:{note_id}",
                    event_type=f"gitlab.{kind}.comment",
                    thread_id=thread_id,
                    channel_id=proj_path,
                    channel_type="ticket",
                    channel_name=f"{proj_path} {ref_sym}{iid_int}",
                    reply_to_id=disc_id,
                    is_thread_scoped=True,
                    sender_id=sender_id,
                    sender_name=sender_name,
                    sender_role="user",
                    addressed=self._mentions_self(body),
                    priority="normal",
                    text=text,
                    url=note_url,
                    meta=meta,
                    occurred_at=parse_iso_ms(created_at),
                )
                self.state.mark_note_seen(note_key)
                emitted += 1

            cmp_new = compare_iso(upd, new_max_ts)
            if cmp_new is not None and cmp_new > 0:
                new_max_ts = upd
                new_boundary = [iid_int]
            elif cmp_new == 0 and iid_int not in new_boundary:
                new_boundary.append(iid_int)

        self.state.set_cursor(cursor_key, new_max_ts, boundary_ids=new_boundary)
        return emitted

    async def _poll_project_pipelines(self, cfg: GitLabConfig, project: str) -> int:
        proj_path = normalize_project_ref(project)
        proj_enc = encode_project(proj_path)
        cursor_key = f"pipeline:{proj_path}"
        prev_cursor = self.state.updated_after.get(cursor_key)

        prev_boundary = set(self.state.boundary_ids.get(cursor_key) or [])
        fetch_per_page = (
            min(MAX_ITEMS_PER_POLL, cfg.max_items_per_poll + len(prev_boundary))
            if prev_cursor
            else cfg.max_items_per_poll
        )
        query: Dict[str, Any] = {
            "status": "failed",
            "order_by": "updated_at",
            "sort": "asc" if prev_cursor else "desc",
            "per_page": fetch_per_page,
        }
        if prev_cursor:
            query["updated_after"] = prev_cursor

        resp = await self.client.get_json(f"/projects/{proj_enc}/pipelines", query=query)
        pipelines = resp.data if isinstance(resp.data, list) else []

        if not prev_cursor:
            for p in pipelines:
                if isinstance(p, dict) and p.get("id") is not None:
                    self.state.mark_pipeline_seen(f"{proj_enc}:{p['id']}")
            max_ts, boundary = _extract_max_updated_and_boundary(
                pipelines,
                resp.headers.get("date"),
                id_field="id",
                ts_fields=("updated_at", "created_at"),
            )
            self.state.set_cursor(
                cursor_key,
                max_ts,
                boundary_ids=boundary,
                set_baseline_if_missing=True,
            )
            return 0

        changed_pipelines: List[Dict[str, Any]] = []
        for p in pipelines:
            if not isinstance(p, dict):
                continue
            pid = p.get("id")
            ts_str = str(p.get("updated_at") or p.get("created_at") or "").strip()
            if pid is None or not ts_str:
                continue
            try:
                pid_int = int(pid)
            except (TypeError, ValueError):
                continue
            cmp_val = compare_iso(ts_str, prev_cursor)
            if cmp_val is None or cmp_val < 0:
                continue
            if cmp_val == 0 and pid_int in prev_boundary:
                continue
            changed_pipelines.append(p)
            if len(changed_pipelines) >= cfg.max_items_per_poll:
                break

        if not changed_pipelines:
            return 0

        emitted = 0
        new_max_ts = prev_cursor
        new_boundary: List[int] = list(prev_boundary)

        # Incremental queries use sort="asc", so iterate forward for chronological processing.
        for p in changed_pipelines:
            pid_int = int(p["id"])
            ts_str = str(p.get("updated_at") or p.get("created_at") or "").strip()
            p_key = f"{proj_enc}:{pid_int}"

            if not self.state.is_pipeline_seen(p_key):
                failed_jobs: List[Dict[str, Any]] = []
                try:
                    jobs_resp = await self.client.get_json(
                        f"/projects/{proj_enc}/pipelines/{pid_int}/jobs",
                        query={"scope[]": "failed", "per_page": 20},
                    )
                    if isinstance(jobs_resp.data, list):
                        failed_jobs = [j for j in jobs_resp.data if isinstance(j, dict)]
                except Exception as exc:
                    sys.stderr.write(
                        f"[gitlab] warning: failed to fetch jobs for pipeline {pid_int}: "
                        f"{redact_sensitive(str(exc), cfg.secrets())}\n"
                    )
                    sys.stderr.flush()

                failed_job_names = [str(j.get("name") or f"job-{j.get('id')}") for j in failed_jobs]
                ref = str(p.get("ref") or "")
                sha = str(p.get("sha") or "")
                short_sha = sha[:8] if sha else ""
                source = str(p.get("source") or "")
                web_url = str(p.get("web_url") or "") or None

                lines = [f"[GitLab Pipeline Failed] {proj_path} pipeline #{pid_int}"]
                details: List[str] = []
                if ref:
                    details.append(f"ref={ref}")
                if short_sha:
                    details.append(f"sha={short_sha}")
                if source:
                    details.append(f"source={source}")
                if details:
                    lines.append(" | ".join(details))
                if failed_job_names:
                    lines.append(f"Failed jobs: {', '.join(failed_job_names)}")
                if web_url:
                    lines.append(f"URL: {web_url}")

                thread_id, _, _ = make_thread_id(proj_path, "pipeline", pid_int)
                meta: Dict[str, Any] = {
                    "kind": "pipeline",
                    "severity": "high",
                    "project": proj_path,
                    "projectEncoded": proj_enc,
                    "pipelineId": pid_int,
                    "ref": ref,
                    "sha": sha,
                    "status": "failed",
                    "failedJobs": failed_job_names,
                }

                await self.connector.push_event(
                    event_id=f"gitlab:pipeline:{proj_enc}:{pid_int}",
                    event_type="gitlab.pipeline.failed",
                    thread_id=thread_id,
                    channel_id=proj_path,
                    channel_type="system",
                    channel_name=proj_path,
                    is_thread_scoped=True,
                    sender_id="gitlab-ci",
                    sender_name="GitLab CI",
                    sender_role="system",
                    addressed=True,
                    priority="high",
                    text="\n".join(lines),
                    url=web_url,
                    meta=meta,
                    occurred_at=parse_iso_ms(ts_str),
                )
                self.state.mark_pipeline_seen(p_key)
                emitted += 1

            cmp_new = compare_iso(ts_str, new_max_ts)
            if cmp_new is not None and cmp_new > 0:
                new_max_ts = ts_str
                new_boundary = [pid_int]
            elif cmp_new == 0 and pid_int not in new_boundary:
                new_boundary.append(pid_int)

        self.state.set_cursor(cursor_key, new_max_ts, boundary_ids=new_boundary)
        return emitted


def _compute_note_floor_iso(baseline_ts: Optional[str], prev_cursor: Optional[str]) -> Optional[str]:
    """Anchor note deduplication to max(baseline_ts, prev_cursor - skew_grace)."""
    base_dt = parse_iso_dt(baseline_ts)
    cursor_dt = parse_iso_dt(prev_cursor)
    skew_dt = (cursor_dt - timedelta(seconds=NOTE_CURSOR_SKEW_GRACE_SEC)) if cursor_dt is not None else None
    if base_dt is not None and skew_dt is not None:
        return format_iso_utc(max(base_dt, skew_dt))
    if base_dt is not None:
        return format_iso_utc(base_dt)
    if skew_dt is not None:
        return format_iso_utc(skew_dt)
    return None


def _raw_token_from_cfg(config: Optional[Dict[str, Any]] = None) -> str:
    """Safely extract raw token string for redaction even when config validation fails."""
    cfg = _cfg_dict(config)
    val = cfg.get("token")
    if isinstance(val, str) and val.strip():
        return val.strip()
    return os.environ.get("GITLAB_TOKEN", "").strip()


def _raw_secrets_from_cfg(config: Optional[Dict[str, Any]] = None) -> Tuple[str, ...]:
    """Safely extract all configured secret tokens (REST token and native mcpToken) for redaction."""
    cfg = _cfg_dict(config)
    secrets: List[str] = []
    tok = _raw_token_from_cfg(config)
    if tok:
        secrets.append(tok)
    raw_mcp = cfg.get("mcpToken")
    mcp_tok = raw_mcp.strip() if isinstance(raw_mcp, str) and raw_mcp.strip() else os.environ.get("GITLAB_MCP_TOKEN", "").strip()
    if mcp_tok and mcp_tok not in secrets:
        secrets.append(mcp_tok)
    return tuple(secrets)


def _extract_discussion_id(note: Dict[str, Any]) -> Optional[str]:
    raw = note.get("discussion_id")
    if not raw and isinstance(note.get("discussion"), dict):
        raw = note["discussion"].get("id")
    if isinstance(raw, str) and DISCUSSION_ID_RE.fullmatch(raw.strip()):
        return raw.strip()
    return None


def _extract_max_updated_and_boundary(
    items: List[Any],
    date_header: Optional[str],
    *,
    id_field: str = "iid",
    ts_fields: Tuple[str, ...] = ("updated_at",),
) -> Tuple[str, List[int]]:
    max_ts: Optional[str] = None
    boundary: List[int] = []
    for item in items:
        if not isinstance(item, dict):
            continue
        upd = ""
        for field_name in ts_fields:
            cand = str(item.get(field_name) or "").strip()
            if cand:
                upd = cand
                break
        item_id = item.get(id_field)
        if not upd or item_id is None:
            continue
        try:
            id_int = int(item_id)
        except (TypeError, ValueError):
            continue
        if max_ts is None:
            max_ts = upd
            boundary = [id_int]
            continue
        cmp_val = compare_iso(upd, max_ts)
        if cmp_val is not None and cmp_val > 0:
            max_ts = upd
            boundary = [id_int]
        elif cmp_val == 0 and id_int not in boundary:
            boundary.append(id_int)
    if max_ts is None:
        max_ts = parse_http_date_iso(date_header) or now_iso_utc()
    return max_ts, boundary


def _extract_max_timestamp(
    items: List[Any],
    fields: Tuple[str, ...],
    date_header: Optional[str],
) -> str:
    max_ts: Optional[str] = None
    for item in items:
        if not isinstance(item, dict):
            continue
        ts = ""
        for f in fields:
            cand = str(item.get(f) or "").strip()
            if cand:
                ts = cand
                break
        if not ts:
            continue
        if max_ts is None:
            max_ts = ts
        else:
            cmp_val = compare_iso(ts, max_ts)
            if cmp_val is not None and cmp_val > 0:
                max_ts = ts
    return max_ts or parse_http_date_iso(date_header) or now_iso_utc()


# ---------- Module-level Client, Poller & Upstream MCP Bridge ----------

gitlab = GitLabClient()
poller = GitLabPoller(conn, gitlab)
_watch_rules_lock_loop: Optional[asyncio.AbstractEventLoop] = None
_watch_rules_lock: Optional[asyncio.Lock] = None
_poll_wake_event_loop: Optional[asyncio.AbstractEventLoop] = None
_poll_wake_event: Optional[asyncio.Event] = None
_poll_wake_pending: bool = False


def _get_watch_rules_lock() -> asyncio.Lock:
    """Lazily return an asyncio.Lock bound cleanly to the current running event loop."""
    global _watch_rules_lock, _watch_rules_lock_loop
    loop = asyncio.get_running_loop()
    if _watch_rules_lock is None or _watch_rules_lock_loop is not loop:
        _watch_rules_lock = asyncio.Lock()
        _watch_rules_lock_loop = loop
    return _watch_rules_lock


def _get_poll_wake_event() -> asyncio.Event:
    """Lazily return an asyncio.Event bound cleanly to the current running event loop."""
    global _poll_wake_event, _poll_wake_event_loop
    loop = asyncio.get_running_loop()
    if _poll_wake_event is None or _poll_wake_event_loop is not loop:
        _poll_wake_event = asyncio.Event()
        _poll_wake_event_loop = loop
        if _poll_wake_pending:
            _poll_wake_event.set()
    return _poll_wake_event


def _get_stop_event() -> asyncio.Event:
    """Return `conn._stop`, safely rebinding if previously associated with a different event loop."""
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


def wake_poller() -> None:
    """Signal the polling loop to run immediately (e.g. after watch-rule mutations)."""
    global _poll_wake_pending
    _poll_wake_pending = True
    try:
        ev = _get_poll_wake_event()
        ev.set()
    except RuntimeError:
        pass


def reset_runtime_for_tests() -> None:
    """Reset module-level runtime state and loop-bound asyncio primitives between tests."""
    global _poll_task, _watch_rules_lock, _watch_rules_lock_loop
    global _poll_wake_event, _poll_wake_event_loop, _poll_wake_pending
    if _poll_task is not None and not _poll_task.done():
        with contextlib.suppress(Exception):
            _poll_task.cancel()
    _poll_task = None
    _watch_rules_lock = None
    _watch_rules_lock_loop = None
    _poll_wake_event = None
    _poll_wake_event_loop = None
    _poll_wake_pending = False
    conn._stop = asyncio.Event()
    conn.unmount_dynamic_mcp_route("/mcp/upstream")
    status_aggregator.reset_for_tests()
    status_aggregator._lock = asyncio.Lock()
    bridge_manager.reset_for_tests()
    bridge_manager._lock = asyncio.Lock()
    poller.watch_rules_override = None
    poller._watch_rules_loaded = False
    poller.state = PollState()
    poller._state_loaded = False
    poller.self_user_id = None
    poller.self_username = ""


def build_gitlab_bridge_spec(
    cfg: GitLabConfig,
) -> Tuple[BridgeRuntimeConfig, Callable[[], Any], Optional[str]]:
    """Build `(BridgeRuntimeConfig, upstream_factory, degraded_reason)` for the configured `mcpMode`.

    - `builtin`: zero external processes, zero upstream HTTP requests.
    - `external`: warm stdio upstream (`gitlab_ext`) with sanitized allowlisted env and CA injection.
    - `native`: GitLab 18.x Streamable HTTP (`gitlab_native`) requiring `mcpToken` (never probes with REST `token`).
    """
    secrets = list(cfg.secrets())

    if cfg.mcp_mode == "external":
        if not cfg.token:
            return (
                BridgeRuntimeConfig(
                    mode="builtin",
                    upstream_server_name="gitlab_ext",
                    upstream_description="",
                ),
                lambda: None,
                "gitlab_ext requires GitLab access token; using built-in tools",
            )
        cmd = validate_cli_command(cfg.external_mcp_command, "externalMcpCommand") or DEFAULT_EXTERNAL_MCP_COMMAND
        args = (
            parse_cli_args(cfg.external_mcp_args, "externalMcpArgs")
            if cfg.external_mcp_args
            else list(DEFAULT_EXTERNAL_MCP_ARGS)
        )
        extra_env: Dict[str, str] = {
            "GITLAB_PERSONAL_ACCESS_TOKEN": cfg.token,
            "GITLAB_API_URL": f"{cfg.base_url}/api/v4",
            "GITLAB_TOOLSETS": cfg.external_mcp_toolsets or DEFAULT_EXTERNAL_MCP_TOOLSETS,
        }
        if cfg.external_mcp_denied_tools_regex:
            extra_env["GITLAB_DENIED_TOOLS_REGEX"] = cfg.external_mcp_denied_tools_regex
        env = build_sanitized_subprocess_env(
            extra_env,
            ca_bundle_path=cfg.ca_bundle_path,
            include_node_ca=True,
        )
        runtime_cfg = BridgeRuntimeConfig(
            mode="external",
            upstream_server_name="gitlab_ext",
            upstream_description=(
                "Federated external GitLab MCP server (warm stdio upstream; complements built-in gitlab server)"
            ),
            route_path="/mcp/upstream",
            deny_regex=cfg.external_mcp_denied_tools_regex or None,
        )

        def _make_stdio_upstream() -> StdioMcpUpstream:
            return StdioMcpUpstream(
                cmd,
                args,
                env=env,
                client_name="yi-console-gitlab",
                client_version=CONNECTOR_VERSION,
                secrets_to_scrub=secrets,
            )

        return runtime_cfg, _make_stdio_upstream, None

    if cfg.mcp_mode == "native":
        if not cfg.mcp_token:
            return (
                BridgeRuntimeConfig(
                    mode="builtin",
                    upstream_server_name="gitlab_native",
                    upstream_description="",
                ),
                lambda: None,
                "gitlab_native requires mcpToken (OAuth or Fine-Grained PAT with mcp scope); using built-in tools",
            )
        native_url = f"{cfg.base_url}/api/v4/mcp"
        runtime_cfg = BridgeRuntimeConfig(
            mode="native",
            upstream_server_name="gitlab_native",
            upstream_description=(
                "GitLab 18.x native Streamable HTTP MCP server (<baseUrl>/api/v4/mcp; complements built-in gitlab server)"
            ),
            route_path="/mcp/upstream",
        )

        def _make_http_upstream() -> HttpMcpUpstream:
            return HttpMcpUpstream(
                native_url,
                headers={"Authorization": f"Bearer {cfg.mcp_token}"},
                ca_bundle_path=cfg.ca_bundle_path,
                client_name="yi-console-gitlab",
                client_version=CONNECTOR_VERSION,
                secrets_to_scrub=secrets,
            )

        return runtime_cfg, _make_http_upstream, None

    return (
        BridgeRuntimeConfig(
            mode="builtin",
            upstream_server_name="gitlab_ext",
            upstream_description="",
        ),
        lambda: None,
        None,
    )


async def start_mcp_bridge(cfg: Optional[GitLabConfig] = None) -> Optional[asyncio.Task[Any]]:
    """Start or reconcile the optional federated upstream MCP bridge according to config."""
    raw_secrets = _raw_secrets_from_cfg(gitlab._config_override)
    raw_mode_val = _cfg_raw("mcpMode", "GITLAB_MCP_MODE", config=gitlab._config_override)
    raw_mode = raw_mode_val.strip().lower() if isinstance(raw_mode_val, str) and raw_mode_val.strip() else "builtin"
    try:
        resolved_cfg = cfg if cfg is not None else gitlab.load_config()
        runtime_cfg, factory, degraded_reason = build_gitlab_bridge_spec(resolved_cfg)
    except ValueError as exc:
        safe_err = redact_sensitive(str(exc), raw_secrets)
        teardown_task = bridge_manager.start_background(
            BridgeRuntimeConfig(mode="builtin", upstream_server_name="gitlab_ext", upstream_description=""),
            lambda: None,
        )
        if teardown_task is not None:
            await teardown_task
        err_lower = safe_err.lower()
        is_mcp_err = any(
            kw in err_lower
            for kw in (
                "mcpmode",
                "mcptoken",
                "externalmcpcommand",
                "externalmcpargs",
                "externalmcptoolsets",
                "externalmcpdeniedtoolsregex",
            )
        )
        if raw_mode in ("external", "native") or is_mcp_err:
            detail = f"Invalid MCP bridge configuration: {safe_err[:160]}"
            bridge_manager._mode = raw_mode if raw_mode in MCP_MODES else "builtin"
            bridge_manager._state = "degraded"
            bridge_manager._detail = detail
            await status_aggregator.set_component("bridge", "degraded", detail)
        else:
            await status_aggregator.clear_component("bridge")
            await status_aggregator.set_component("poll", "error", safe_err[:200])
        return None

    if degraded_reason is not None:
        teardown_task = bridge_manager.start_background(runtime_cfg, factory)
        if teardown_task is not None:
            await teardown_task
        bridge_manager._mode = resolved_cfg.mcp_mode
        bridge_manager._state = "degraded"
        bridge_manager._detail = degraded_reason
        await status_aggregator.set_component("bridge", "degraded", degraded_reason)
        return None

    task = bridge_manager.start_background(runtime_cfg, factory)
    if runtime_cfg.mode == "builtin" and task is None:
        await status_aggregator.clear_component("bridge")
    return task


# ---------- YCP Outbox & Context Handlers ----------


def _resolve_outbox_target(
    env: Dict[str, Any],
) -> Tuple[str, str, str, str, Optional[str]]:
    """Resolve `(kind, project_path, project_enc, ref_id, discussion_id)` from an OutboxEnvelope."""
    target = env.get("target") if isinstance(env.get("target"), dict) else {}
    payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
    pmeta = payload.get("meta") if isinstance(payload.get("meta"), dict) else {}
    bmeta = env.get("bindingMeta") if isinstance(env.get("bindingMeta"), dict) else {}

    raw_disc = (
        pmeta.get("discussion_id")
        or pmeta.get("discussionId")
        or bmeta.get("discussion_id")
        or bmeta.get("discussionId")
    )
    if not raw_disc:
        reply_to = str(target.get("replyToId") or "").strip()
        if reply_to.startswith("discussion:"):
            raw_disc = reply_to[len("discussion:") :].strip()
        elif reply_to and not reply_to.startswith(("note:", "mr:", "issue:", "gitlab:")):
            raw_disc = reply_to

    discussion_id: Optional[str] = None
    if raw_disc is not None and str(raw_disc).strip():
        try:
            discussion_id = validate_discussion_id(str(raw_disc).strip())
        except ValueError as exc:
            raise OutboxError(str(exc), disposition="permanent") from exc

    thread_id = str(target.get("threadId") or "").strip()
    if thread_id:
        parsed = parse_thread_id(thread_id)
        if parsed is None:
            raise OutboxError(
                f"Invalid GitLab target threadId: {redact_sensitive(thread_id)!r}",
                disposition="permanent",
            )
        kind, proj_path, proj_enc, ref_id = parsed
        if kind == "pipeline":
            # Allow replying to a pipeline thread if meta carries a commit SHA or MR IID.
            mr_iid = pmeta.get("mrIid") if pmeta.get("mrIid") is not None else pmeta.get("mr_iid")
            sha = pmeta.get("commitSha") or pmeta.get("commit_sha") or pmeta.get("sha")
            try:
                if mr_iid is not None:
                    return "mr", proj_path, proj_enc, str(validate_positive_int(mr_iid, "mrIid")), discussion_id
                if sha:
                    return "commit", proj_path, proj_enc, validate_commit_sha(str(sha)), None
            except ValueError as exc:
                raise OutboxError(str(exc), disposition="permanent") from exc
            raise OutboxError(
                "GitLab pipelines do not accept direct comments; target an MR, Issue, or Commit thread",
                disposition="permanent",
            )
        if kind == "todo":
            raise OutboxError(
                "This GitLab Todo target does not map to a commentable MR, Issue, or Commit",
                disposition="permanent",
            )
        return kind, proj_path, proj_enc, ref_id, discussion_id

    # Fallback: resolve from payload.meta / bindingMeta / target.channelId.
    raw_proj = (
        pmeta.get("project")
        or pmeta.get("projectPath")
        or target.get("channelId")
        or bmeta.get("project")
    )
    if not raw_proj:
        raise OutboxError("Missing GitLab target threadId or project metadata", disposition="permanent")
    try:
        proj_path = normalize_project_ref(str(raw_proj))
        proj_enc = encode_project(proj_path)
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc

    mr_iid = pmeta.get("mrIid") if pmeta.get("mrIid") is not None else pmeta.get("mr_iid")
    issue_iid = pmeta.get("issueIid") if pmeta.get("issueIid") is not None else pmeta.get("issue_iid")
    commit_sha = pmeta.get("commitSha") or pmeta.get("commit_sha")
    try:
        if mr_iid is not None:
            return "mr", proj_path, proj_enc, str(validate_positive_int(mr_iid, "mrIid")), discussion_id
        if issue_iid is not None:
            return "issue", proj_path, proj_enc, str(validate_positive_int(issue_iid, "issueIid")), discussion_id
        if commit_sha:
            return "commit", proj_path, proj_enc, validate_commit_sha(str(commit_sha)), None
    except ValueError as exc:
        raise OutboxError(str(exc), disposition="permanent") from exc

    raise OutboxError(
        "Missing GitLab target mrIid, issueIid, or commitSha for outbound reply",
        disposition="permanent",
    )


def _map_outbox_http_error(exc: GitLabHttpError) -> OutboxError:
    if exc.status_code == 429:
        return OutboxError(
            str(exc),
            disposition="retryable",
            retry_after_sec=exc.retry_after_sec or 30,
        )
    if exc.status_code == 408 or exc.status_code >= 500:
        return OutboxError(
            str(exc),
            disposition="retryable",
            retry_after_sec=exc.retry_after_sec,
        )
    # 401/403/404/400/422/3xx redirects are non-retryable permanent failures.
    return OutboxError(str(exc), disposition="permanent")


@conn.on_outbox
async def handle_outbox(env: Dict[str, Any]) -> Optional[str]:
    action = str(env.get("action") or "reply").strip().lower()
    if action not in ("reply", "send", "notify", "confirm"):
        raise OutboxError(f"Unsupported GitLab outbox action: {action!r}", disposition="permanent")

    payload = env.get("payload") if isinstance(env.get("payload"), dict) else {}
    text = str(payload.get("text") or "").strip()
    if not text:
        raise OutboxError("Outbound GitLab comment text must not be empty", disposition="permanent")

    raw_secrets = _raw_secrets_from_cfg(gitlab._config_override)
    try:
        kind, _proj_path, proj_enc, ref_id, discussion_id = _resolve_outbox_target(env)
        if kind == "mr":
            if discussion_id:
                path = f"/projects/{proj_enc}/merge_requests/{ref_id}/discussions/{discussion_id}/notes"
            else:
                path = f"/projects/{proj_enc}/merge_requests/{ref_id}/notes"
            resp = await gitlab.post_json(path, {"body": text}, max_retries_429=0)
        elif kind == "issue":
            if discussion_id:
                path = f"/projects/{proj_enc}/issues/{ref_id}/discussions/{discussion_id}/notes"
            else:
                path = f"/projects/{proj_enc}/issues/{ref_id}/notes"
            resp = await gitlab.post_json(path, {"body": text}, max_retries_429=0)
        elif kind == "commit":
            path = f"/projects/{proj_enc}/repository/commits/{ref_id}/comments"
            resp = await gitlab.post_json(path, {"note": text}, max_retries_429=0)
        else:
            raise OutboxError(f"Unsupported GitLab target kind: {kind!r}", disposition="permanent")
    except OutboxError:
        raise
    except GitLabHttpError as exc:
        raise _map_outbox_http_error(exc) from exc
    except ValueError as exc:
        raise OutboxError(redact_sensitive(str(exc), raw_secrets), disposition="permanent") from exc
    except Exception as exc:
        raise OutboxError(redact_sensitive(str(exc), raw_secrets), disposition="retryable") from exc

    if isinstance(resp.data, dict) and resp.data.get("id") is not None:
        return str(resp.data["id"])
    return f"gitlab:{proj_enc}:{kind}:{ref_id}"


@conn.on_context
async def handle_context(params: Dict[str, Any]) -> Dict[str, Any]:
    thread_id = str(params.get("threadId") or "").strip()
    if not thread_id:
        return {"messages": [], "nextCursor": None}
    parsed = parse_thread_id(thread_id)
    if parsed is None:
        raise ValueError(f"Invalid GitLab threadId: {redact_sensitive(thread_id)!r}")
    kind, proj_path, proj_enc, ref_id = parsed
    limit = parse_strict_int(params.get("limit"), "limit", default=20, min_val=1, max_val=100)
    raw_cursor = params.get("cursor")
    page = 1
    if raw_cursor is not None and str(raw_cursor).strip():
        page = validate_positive_int(raw_cursor, "cursor")

    if kind == "pipeline":
        messages: List[Dict[str, Any]] = []
        if page == 1:
            p_resp = await gitlab.get_json(f"/projects/{proj_enc}/pipelines/{ref_id}")
            p_obj = p_resp.data if isinstance(p_resp.data, dict) else {}
            summary = (
                f"Pipeline #{ref_id} ({proj_path}) status={p_obj.get('status')} "
                f"ref={p_obj.get('ref')} sha={str(p_obj.get('sha') or '')[:8]}"
            )
            messages.append(
                {
                    "id": f"pipeline:{ref_id}",
                    "sender": {"id": "gitlab-ci", "name": "GitLab CI", "role": "system"},
                    "occurredAt": parse_iso_ms(p_obj.get("created_at")),
                    "text": summary,
                    "url": p_obj.get("web_url"),
                }
            )
        jobs_resp = await gitlab.get_json(
            f"/projects/{proj_enc}/pipelines/{ref_id}/jobs",
            query={"page": page, "per_page": limit},
        )
        jobs = jobs_resp.data if isinstance(jobs_resp.data, list) else []
        for j in jobs:
            if not isinstance(j, dict):
                continue
            messages.append(
                {
                    "id": f"job:{j.get('id')}",
                    "sender": {"id": "gitlab-ci", "name": "GitLab CI", "role": "system"},
                    "occurredAt": parse_iso_ms(j.get("finished_at") or j.get("created_at")),
                    "text": (
                        f"Job {j.get('name')} (stage={j.get('stage')}): status={j.get('status')}"
                        + (f", reason={j.get('failure_reason')}" if j.get("failure_reason") else "")
                    ),
                    "url": j.get("web_url"),
                }
            )
        next_cursor = _resolve_next_page(jobs_resp.headers, page, len(jobs), limit)
        return {"messages": messages, "nextCursor": next_cursor}

    if kind not in ("mr", "issue"):
        raise ValueError(f"context/read is supported for mr, issue, or pipeline threads, got {kind!r}")

    resource = "merge_requests" if kind == "mr" else "issues"
    messages = []
    web_url = ""

    if page == 1:
        item_resp = await gitlab.get_json(f"/projects/{proj_enc}/{resource}/{ref_id}")
        item = item_resp.data if isinstance(item_resp.data, dict) else {}
        title = str(item.get("title") or "").strip()
        desc = str(item.get("description") or "").strip()
        web_url = str(item.get("web_url") or "").strip()
        author = item.get("author") if isinstance(item.get("author"), dict) else {}
        ref_sym = "!" if kind == "mr" else "#"
        opening_text = f"[{proj_path} {ref_sym}{ref_id}] {title}"
        if desc:
            opening_text = f"{opening_text}\n\n{desc}"
        messages.append(
            {
                "id": f"{kind}:{ref_id}",
                "sender": {
                    "id": str(author.get("username") or author.get("id") or "unknown"),
                    "name": str(author.get("name") or author.get("username") or "unknown"),
                    "role": "user",
                },
                "occurredAt": parse_iso_ms(item.get("created_at")),
                "text": opening_text,
                "url": web_url or None,
            }
        )

    notes_resp = await gitlab.get_json(
        f"/projects/{proj_enc}/{resource}/{ref_id}/notes",
        query={"order_by": "created_at", "sort": "asc", "page": page, "per_page": limit},
    )
    notes = notes_resp.data if isinstance(notes_resp.data, list) else []
    for note in notes:
        if not isinstance(note, dict):
            continue
        if bool(note.get("system")):
            continue
        nid = str(note.get("id") or "")
        author = note.get("author") if isinstance(note.get("author"), dict) else {}
        note_url = f"{web_url}#note_{nid}" if (web_url and nid) else None
        messages.append(
            {
                "id": nid,
                "sender": {
                    "id": str(author.get("username") or author.get("id") or "unknown"),
                    "name": str(author.get("name") or author.get("username") or "unknown"),
                    "role": "user",
                },
                "occurredAt": parse_iso_ms(note.get("created_at")),
                "text": str(note.get("body") or ""),
                "url": note_url,
            }
        )

    next_cursor = _resolve_next_page(notes_resp.headers, page, len(notes), limit)
    return {"messages": messages, "nextCursor": next_cursor}


def _resolve_next_page(headers: Dict[str, str], page: int, item_count: int, limit: int) -> Optional[str]:
    if "x-next-page" in headers:
        nxt = headers["x-next-page"].strip()
        if not nxt:
            return None
        try:
            return str(validate_positive_int(nxt, "x-next-page"))
        except ValueError:
            return None
    return str(page + 1) if item_count >= limit else None


# ---------- 12 Built-in Standard MCP Tools ----------


async def _read_watch_rules_for_tool(
    connector: YcpConnector,
    target_poller: GitLabPoller,
    defaults: WatchRules,
) -> Tuple[WatchRules, str]:
    """Load effective watch rules from KV when available, syncing the target poller cache."""
    try:
        raw = await connector.kv_get(KV_WATCH_RULES_KEY)
    except RuntimeError as exc:
        if "not connected" in str(exc).lower():
            if target_poller.watch_rules_override is not None:
                return target_poller.watch_rules_override, "kv_override"
            return defaults, "config"
        raise
    override = WatchRules.from_kv_json(raw, defaults)
    target_poller.apply_watch_rules_override(override)
    if override is not None:
        return override, "kv_override"
    return defaults, "config"


@conn.mcp_tool(
    name="gitlab_get_watch_rules",
    domain="watch_rule",
    description="Inspect effective GitLab polling watch rules (KV override vs static config defaults) and MCP bridge status.",
    read_only=True,
    destructive=False,
    input_schema={"type": "object", "properties": {}},
)
async def tool_get_watch_rules(inp: Dict[str, Any]) -> Dict[str, Any]:
    _ = inp
    async with _get_watch_rules_lock():
        cfg = gitlab.load_config()
        defaults = WatchRules.from_config(cfg)
        effective, source = await _read_watch_rules_for_tool(conn, poller, defaults)
        return {
            "source": source,
            "projects": list(effective.projects),
            "watchTodos": effective.watch_todos,
            "watchComments": effective.watch_comments,
            "watchPipelines": effective.watch_pipelines,
            "configDefaults": defaults.to_dict(),
            "mcpBridge": bridge_manager.status_summary(),
        }


@conn.mcp_tool(
    name="gitlab_set_watch_rules",
    domain="watch_rule",
    description=(
        "Dynamically update GitLab polling watch rules (projects, watchTodos, watchComments, watchPipelines) "
        "persisted in connector KV. Validates projects live against GitLab before saving and wakes the poller immediately."
    ),
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "mode": {
                "type": "string",
                "enum": ["replace", "add_projects", "remove_projects", "reset"],
                "default": "replace",
                "description": (
                    "replace: set projects/toggles; add_projects: append validated projects; "
                    "remove_projects: stop watching listed projects; reset: clear KV override and revert to static config."
                ),
            },
            "projects": {
                "anyOf": [
                    {"type": "array", "items": {"type": "string"}},
                    {"type": "string"},
                ],
                "description": (
                    f"Project paths (e.g. group/sub/repo) or numeric IDs as a list or comma-separated string "
                    f"(max {MAX_WATCH_PROJECTS} total watched projects)."
                ),
            },
            "watchTodos": {"type": "boolean", "description": "Enable or disable polling pending GitLab Todos."},
            "watchComments": {
                "type": "boolean",
                "description": "Enable or disable polling MR and Issue comments in watched projects.",
            },
            "watchPipelines": {
                "type": "boolean",
                "description": "Enable or disable polling failed CI/CD pipelines in watched projects.",
            },
        },
    },
)
async def tool_set_watch_rules(inp: Dict[str, Any]) -> Dict[str, Any]:
    mode = parse_strict_str(inp.get("mode"), "mode", required=False, default="replace").lower() or "replace"
    if mode not in ("replace", "add_projects", "remove_projects", "reset"):
        raise ValueError(
            f"Invalid mode {mode!r}; expected one of: replace, add_projects, remove_projects, reset"
        )

    raw_wt = inp["watchTodos"] if "watchTodos" in inp else inp.get("watch_todos")
    raw_wc = inp["watchComments"] if "watchComments" in inp else inp.get("watch_comments")
    raw_wp = inp["watchPipelines"] if "watchPipelines" in inp else inp.get("watch_pipelines")
    watch_todos_arg = None if raw_wt is None else parse_strict_bool(raw_wt, "watchTodos", default=True)
    watch_comments_arg = None if raw_wc is None else parse_strict_bool(raw_wc, "watchComments", default=True)
    watch_pipelines_arg = None if raw_wp is None else parse_strict_bool(raw_wp, "watchPipelines", default=True)

    has_projects_arg = "projects" in inp and inp["projects"] is not None
    parsed_projects = parse_watch_projects_input(inp["projects"]) if has_projects_arg else []

    async with _get_watch_rules_lock():
        cfg = gitlab.load_config()
        defaults = WatchRules.from_config(cfg)

        if mode == "reset":
            await conn.kv_set(KV_WATCH_RULES_KEY, None)
            poller.apply_watch_rules_override(None)
            wake_poller()
            return {
                "updated": True,
                "mode": "reset",
                "source": "config",
                "projects": list(defaults.projects),
                "watchTodos": defaults.watch_todos,
                "watchComments": defaults.watch_comments,
                "watchPipelines": defaults.watch_pipelines,
                "configDefaults": defaults.to_dict(),
                "mcpBridge": bridge_manager.status_summary(),
            }

        current, _source = await _read_watch_rules_for_tool(conn, poller, defaults)

        if mode == "replace":
            if has_projects_arg:
                new_projects = list(parsed_projects)
                projects_to_validate = list(parsed_projects)
            else:
                new_projects = list(current.projects)
                projects_to_validate = []
        elif mode == "add_projects":
            if not parsed_projects:
                raise ValueError("projects must contain at least one project when mode='add_projects'")
            current_set = set(current.projects)
            added = [p for p in parsed_projects if p not in current_set]
            new_projects = list(current.projects) + added
            projects_to_validate = list(parsed_projects)
        else:  # remove_projects
            if not parsed_projects:
                raise ValueError("projects must contain at least one project when mode='remove_projects'")
            remove_set = set(parsed_projects)
            new_projects = [p for p in current.projects if p not in remove_set]
            projects_to_validate = []

        if len(new_projects) > MAX_WATCH_PROJECTS:
            raise ValueError(
                f"Cannot watch more than {MAX_WATCH_PROJECTS} projects (requested {len(new_projects)})"
            )

        # Live-validate every target/added project BEFORE mutating KV or in-memory state.
        for proj in projects_to_validate:
            proj_enc = encode_project(proj)
            try:
                resp = await gitlab.get_json(f"/projects/{proj_enc}", max_retries_429=1)
            except GitLabHttpError as exc:
                safe_err = redact_sensitive(str(exc), cfg.secrets())
                raise ValueError(f"Cannot watch GitLab project '{proj}': {safe_err}") from exc
            if not isinstance(resp.data, dict) or resp.data.get("id") is None:
                raise ValueError(f"Cannot watch GitLab project '{proj}': unexpected GitLab API response")

        new_rules = WatchRules(
            projects=new_projects,
            watch_todos=current.watch_todos if watch_todos_arg is None else watch_todos_arg,
            watch_comments=current.watch_comments if watch_comments_arg is None else watch_comments_arg,
            watch_pipelines=current.watch_pipelines if watch_pipelines_arg is None else watch_pipelines_arg,
        )
        serialized = json.dumps(new_rules.to_dict(), ensure_ascii=False, separators=(",", ":"))
        await conn.kv_set(KV_WATCH_RULES_KEY, serialized)
        poller.apply_watch_rules_override(new_rules)
        wake_poller()
        return {
            "updated": True,
            "mode": mode,
            "source": "kv_override",
            "projects": list(new_rules.projects),
            "watchTodos": new_rules.watch_todos,
            "watchComments": new_rules.watch_comments,
            "watchPipelines": new_rules.watch_pipelines,
            "configDefaults": defaults.to_dict(),
            "mcpBridge": bridge_manager.status_summary(),
        }


@conn.mcp_tool(
    name="gitlab_list_issues",
    domain="issue",
    description="List Issues in a GitLab project with optional state, label, assignee, and search filters.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "state": {
                "type": "string",
                "enum": ["opened", "closed", "all"],
                "default": "opened",
            },
            "labels": {"type": "string", "description": "Optional comma-separated label names."},
            "assigneeUsername": {"type": "string", "description": "Optional assignee username filter."},
            "search": {"type": "string", "description": "Optional search text matching title/description."},
            "limit": {"type": "integer", "default": 20, "minimum": 1, "maximum": 50},
        },
        "required": ["project"],
    },
)
async def tool_list_issues(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    state = parse_strict_str(inp.get("state"), "state", required=False, default="opened").lower() or "opened"
    if state not in ("opened", "closed", "all"):
        raise ValueError(f"Invalid issue state: {state!r}")
    labels = parse_strict_str(inp.get("labels"), "labels", required=False, default="")
    raw_assignee = inp["assigneeUsername"] if "assigneeUsername" in inp else inp.get("assignee_username")
    assignee_username = parse_strict_str(raw_assignee, "assigneeUsername", required=False, default="")
    search = parse_strict_str(inp.get("search"), "search", required=False, default="")
    limit = parse_strict_int(inp.get("limit"), "limit", default=20, min_val=1, max_val=50)

    query: Dict[str, Any] = {
        "state": state,
        "order_by": "updated_at",
        "sort": "desc",
        "per_page": limit,
    }
    if labels:
        query["labels"] = labels
    if assignee_username:
        query["assignee_username"] = assignee_username
    if search:
        query["search"] = search

    resp = await gitlab.get_json(f"/projects/{proj_enc}/issues", query=query)
    raw_items = resp.data if isinstance(resp.data, list) else []
    issues = [
        {
            "iid": i.get("iid"),
            "title": i.get("title"),
            "state": i.get("state"),
            "author": (i.get("author") or {}).get("username") if isinstance(i.get("author"), dict) else None,
            "assignees": [
                a.get("username")
                for a in (i.get("assignees") or [])
                if isinstance(a, dict) and a.get("username")
            ],
            "labels": i.get("labels") or [],
            "updatedAt": i.get("updated_at"),
            "webUrl": i.get("web_url"),
        }
        for i in raw_items
        if isinstance(i, dict)
    ]
    return {"project": proj_path, "issues": issues}


@conn.mcp_tool(
    name="gitlab_list_pipelines",
    domain="pipeline",
    description="List CI/CD pipelines in a GitLab project with optional ref and status filters.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "ref": {"type": "string", "description": "Optional branch or tag ref filter."},
            "status": {
                "type": "string",
                "enum": list(GITLAB_PIPELINE_STATUSES),
                "description": "Optional GitLab pipeline status filter.",
            },
            "limit": {"type": "integer", "default": 20, "minimum": 1, "maximum": 50},
        },
        "required": ["project"],
    },
)
async def tool_list_pipelines(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    ref = parse_strict_str(inp.get("ref"), "ref", required=False, default="")
    status = parse_strict_str(inp.get("status"), "status", required=False, default="").lower()
    if status and status not in GITLAB_PIPELINE_STATUSES:
        raise ValueError(
            f"Invalid pipeline status {status!r}; expected one of: {', '.join(GITLAB_PIPELINE_STATUSES)}"
        )
    limit = parse_strict_int(inp.get("limit"), "limit", default=20, min_val=1, max_val=50)

    query: Dict[str, Any] = {
        "order_by": "updated_at",
        "sort": "desc",
        "per_page": limit,
    }
    if ref:
        query["ref"] = ref
    if status:
        query["status"] = status

    resp = await gitlab.get_json(f"/projects/{proj_enc}/pipelines", query=query)
    raw_items = resp.data if isinstance(resp.data, list) else []
    pipelines = [
        {
            "id": p.get("id"),
            "iid": p.get("iid"),
            "status": p.get("status"),
            "ref": p.get("ref"),
            "sha": p.get("sha"),
            "source": p.get("source"),
            "createdAt": p.get("created_at"),
            "updatedAt": p.get("updated_at"),
            "webUrl": p.get("web_url"),
        }
        for p in raw_items
        if isinstance(p, dict)
    ]
    return {"project": proj_path, "pipelines": pipelines}


@conn.mcp_tool(
    name="gitlab_get_job_trace",
    domain="pipeline",
    description="Fetch the tail log trace of a GitLab CI/CD job (UTF-8 boundary-safe and secret-redacted).",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "jobId": {"type": "integer", "description": "CI/CD Job ID."},
            "maxBytes": {
                "type": "integer",
                "default": DEFAULT_JOB_TRACE_MAX_BYTES,
                "minimum": MIN_JOB_TRACE_MAX_BYTES,
                "maximum": MAX_JOB_TRACE_MAX_BYTES,
                "description": "Maximum tail bytes to return (clamped to 1024..16384).",
            },
        },
        "required": ["project", "jobId"],
    },
)
async def tool_get_job_trace(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    raw_job_id = inp["jobId"] if "jobId" in inp else inp.get("job_id")
    job_id = validate_positive_int(raw_job_id, "jobId")
    raw_max_bytes = inp["maxBytes"] if "maxBytes" in inp else inp.get("max_bytes")
    if raw_max_bytes is None:
        max_bytes = DEFAULT_JOB_TRACE_MAX_BYTES
    elif isinstance(raw_max_bytes, bool) or not isinstance(raw_max_bytes, int):
        raise ValueError("maxBytes must be an integer")
    else:
        max_bytes = max(MIN_JOB_TRACE_MAX_BYTES, min(MAX_JOB_TRACE_MAX_BYTES, raw_max_bytes))

    cfg = gitlab.load_config()
    trace_path = f"/projects/{proj_enc}/jobs/{job_id}/trace"
    range_bytes = max(1024, min(MAX_JOB_TRACE_DOWNLOAD_BYTES, max(max_bytes + 4096, 65536)))
    raw_resp: Optional[GitLabRawResponse] = None
    try:
        raw_resp = await gitlab.get_raw(
            trace_path,
            extra_headers={"Range": f"bytes=-{range_bytes}"},
            max_download_bytes=MAX_JOB_TRACE_DOWNLOAD_BYTES,
        )
    except GitLabHttpError as exc:
        if exc.status_code != 416:
            raise
        _cr_start, _cr_end, cr_total = _parse_content_range(exc.headers.get("content-range"))
        if cr_total == 0:
            raw_resp = GitLabRawResponse(
                status=200,
                data=b"",
                headers=exc.headers,
                total_bytes=0,
                hit_download_cap=False,
                range_start=0,
            )
        elif cr_total is not None and cr_total > 0:
            start_off = max(0, cr_total - range_bytes)
            try:
                raw_resp = await gitlab.get_raw(
                    trace_path,
                    extra_headers={"Range": f"bytes={start_off}-{cr_total - 1}"},
                    max_download_bytes=MAX_JOB_TRACE_DOWNLOAD_BYTES,
                )
            except GitLabHttpError as exc2:
                if exc2.status_code != 416:
                    raise
                raw_resp = None
        if raw_resp is None:
            raw_resp = await gitlab.get_raw(
                trace_path,
                max_download_bytes=MAX_JOB_TRACE_DOWNLOAD_BYTES,
            )

    head_clipped = raw_resp.status == 206 and raw_resp.range_start > 0
    text, _tail_bytes, truncated = _slice_utf8_tail(
        raw_resp.data,
        max_bytes,
        head_clipped=head_clipped,
        end_clipped=raw_resp.hit_download_cap,
    )
    safe_trace = redact_sensitive(text, cfg.secrets())
    return {
        "project": proj_path,
        "jobId": job_id,
        "trace": safe_trace,
        "truncated": truncated,
        "downloadCapReached": bool(raw_resp.hit_download_cap),
        "totalBytes": raw_resp.total_bytes,
        "returnedBytes": len(safe_trace.encode("utf-8")),
    }


@conn.mcp_tool(
    name="gitlab_list_projects",
    domain="project",
    description="List accessible GitLab projects (optionally filtered by search query).",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "search": {"type": "string", "description": "Optional search keyword."},
            "membership": {
                "type": "boolean",
                "default": True,
                "description": "Limit to projects the authenticated user is a member of.",
            },
            "limit": {"type": "integer", "default": 20, "minimum": 1, "maximum": 100},
        },
    },
)
async def tool_list_projects(inp: Dict[str, Any]) -> Dict[str, Any]:
    limit = parse_strict_int(inp.get("limit"), "limit", default=20, min_val=1, max_val=100)
    membership = parse_strict_bool(inp.get("membership"), "membership", default=True)
    query: Dict[str, Any] = {
        "membership": membership,
        "order_by": "last_activity_at",
        "sort": "desc",
        "per_page": limit,
    }
    search = parse_strict_str(inp.get("search"), "search", required=False, default="")
    if search:
        query["search"] = search
    resp = await gitlab.get_json("/projects", query=query)
    raw_items = resp.data if isinstance(resp.data, list) else []
    projects = [
        {
            "id": p.get("id"),
            "pathWithNamespace": p.get("path_with_namespace"),
            "name": p.get("name"),
            "description": p.get("description"),
            "defaultBranch": p.get("default_branch"),
            "visibility": p.get("visibility"),
            "webUrl": p.get("web_url"),
            "lastActivityAt": p.get("last_activity_at"),
        }
        for p in raw_items
        if isinstance(p, dict)
    ]
    return {"projects": projects}


@conn.mcp_tool(
    name="gitlab_list_mrs",
    domain="merge_request",
    description="List Merge Requests in a GitLab project.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "state": {
                "type": "string",
                "enum": ["opened", "closed", "merged", "all"],
                "default": "opened",
            },
            "limit": {"type": "integer", "default": 20, "minimum": 1, "maximum": 100},
        },
        "required": ["project"],
    },
)
async def tool_list_mrs(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    state = parse_strict_str(inp.get("state"), "state", required=False, default="opened").lower()
    if not state:
        state = "opened"
    if state not in ("opened", "closed", "merged", "all"):
        raise ValueError(f"Invalid MR state: {state!r}")
    limit = parse_strict_int(inp.get("limit"), "limit", default=20, min_val=1, max_val=100)
    resp = await gitlab.get_json(
        f"/projects/{proj_enc}/merge_requests",
        query={"state": state, "order_by": "updated_at", "sort": "desc", "per_page": limit},
    )
    raw_items = resp.data if isinstance(resp.data, list) else []
    mrs = [
        {
            "iid": m.get("iid"),
            "title": m.get("title"),
            "state": m.get("state"),
            "draft": bool(m.get("draft")),
            "author": (m.get("author") or {}).get("username") if isinstance(m.get("author"), dict) else None,
            "sourceBranch": m.get("source_branch"),
            "targetBranch": m.get("target_branch"),
            "updatedAt": m.get("updated_at"),
            "webUrl": m.get("web_url"),
        }
        for m in raw_items
        if isinstance(m, dict)
    ]
    return {"project": proj_path, "mergeRequests": mrs}


@conn.mcp_tool(
    name="gitlab_get_mr",
    domain="merge_request",
    description="Fetch Merge Request metadata and a safely truncated diff/changes summary.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "iid": {"type": "integer", "description": "Merge Request IID."},
            "includeChanges": {"type": "boolean", "default": True},
            "maxDiffChars": {"type": "integer", "default": DEFAULT_MAX_DIFF_CHARS, "minimum": 500, "maximum": 40000},
        },
        "required": ["project", "iid"],
    },
)
async def tool_get_mr(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    iid = validate_positive_int(inp.get("iid"), "iid")
    raw_inc = inp["includeChanges"] if "includeChanges" in inp else inp.get("include_changes")
    include_changes = parse_strict_bool(raw_inc, "includeChanges", default=True)
    raw_max_diff = inp["maxDiffChars"] if "maxDiffChars" in inp else inp.get("max_diff_chars")
    max_diff_chars = parse_strict_int(
        raw_max_diff,
        "maxDiffChars",
        default=DEFAULT_MAX_DIFF_CHARS,
        min_val=MIN_DIFF_CHARS,
        max_val=MAX_DIFF_CHARS,
    )

    mr_resp = await gitlab.get_json(f"/projects/{proj_enc}/merge_requests/{iid}")
    mr = mr_resp.data if isinstance(mr_resp.data, dict) else {}

    changes_out: List[Dict[str, Any]] = []
    total_files = 0
    truncated = False
    if include_changes:
        try:
            ch_resp = await gitlab.get_json(f"/projects/{proj_enc}/merge_requests/{iid}/changes")
            ch_data = ch_resp.data if isinstance(ch_resp.data, dict) else {}
            raw_changes = ch_data.get("changes") if isinstance(ch_data.get("changes"), list) else []
            total_files = len(raw_changes)
            remaining = max_diff_chars
            for idx, ch in enumerate(raw_changes):
                if not isinstance(ch, dict):
                    continue
                if idx >= MAX_DIFF_FILES:
                    truncated = True
                    break
                diff_text = str(ch.get("diff") or "")
                if remaining <= 0:
                    truncated = True
                    shown_diff = "[omitted: diff budget exceeded]"
                elif len(diff_text) > remaining:
                    truncated = True
                    shown_diff = diff_text[:remaining] + "\n... [diff truncated]"
                    remaining = 0
                else:
                    shown_diff = diff_text
                    remaining -= len(diff_text)
                changes_out.append(
                    {
                        "oldPath": ch.get("old_path"),
                        "newPath": ch.get("new_path"),
                        "newFile": bool(ch.get("new_file")),
                        "renamedFile": bool(ch.get("renamed_file")),
                        "deletedFile": bool(ch.get("deleted_file")),
                        "diff": shown_diff,
                    }
                )
        except GitLabHttpError as exc:
            if exc.status_code != 404:
                raise

    author = mr.get("author") if isinstance(mr.get("author"), dict) else {}
    return {
        "project": proj_path,
        "iid": mr.get("iid", iid),
        "title": mr.get("title"),
        "description": str(mr.get("description") or "")[:10000],
        "state": mr.get("state"),
        "draft": bool(mr.get("draft")),
        "author": {"username": author.get("username"), "name": author.get("name")},
        "sourceBranch": mr.get("source_branch"),
        "targetBranch": mr.get("target_branch"),
        "mergeStatus": mr.get("merge_status"),
        "detailedMergeStatus": mr.get("detailed_merge_status"),
        "labels": mr.get("labels") or [],
        "webUrl": mr.get("web_url"),
        "createdAt": mr.get("created_at"),
        "updatedAt": mr.get("updated_at"),
        "totalFilesChanged": total_files,
        "changesTruncated": truncated,
        "changes": changes_out,
    }


@conn.mcp_tool(
    name="gitlab_get_issue",
    domain="issue",
    description="Fetch GitLab Issue details and recent notes.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "iid": {"type": "integer", "description": "Issue IID."},
            "notesLimit": {"type": "integer", "default": 20, "minimum": 1, "maximum": 100},
        },
        "required": ["project", "iid"],
    },
)
async def tool_get_issue(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    iid = validate_positive_int(inp.get("iid"), "iid")
    raw_notes_limit = inp["notesLimit"] if "notesLimit" in inp else inp.get("notes_limit")
    notes_limit = parse_strict_int(raw_notes_limit, "notesLimit", default=20, min_val=1, max_val=100)

    issue_resp = await gitlab.get_json(f"/projects/{proj_enc}/issues/{iid}")
    issue = issue_resp.data if isinstance(issue_resp.data, dict) else {}
    notes_resp = await gitlab.get_json(
        f"/projects/{proj_enc}/issues/{iid}/notes",
        query={"order_by": "created_at", "sort": "desc", "per_page": notes_limit},
    )
    raw_notes = notes_resp.data if isinstance(notes_resp.data, list) else []
    notes = []
    for n in reversed(raw_notes):
        if not isinstance(n, dict) or bool(n.get("system")):
            continue
        author = n.get("author") if isinstance(n.get("author"), dict) else {}
        notes.append(
            {
                "id": n.get("id"),
                "author": author.get("username") or author.get("name"),
                "body": str(n.get("body") or "")[:4000],
                "createdAt": n.get("created_at"),
            }
        )
    author = issue.get("author") if isinstance(issue.get("author"), dict) else {}
    assignees = [
        a.get("username")
        for a in (issue.get("assignees") or [])
        if isinstance(a, dict) and a.get("username")
    ]
    return {
        "project": proj_path,
        "iid": issue.get("iid", iid),
        "title": issue.get("title"),
        "description": str(issue.get("description") or "")[:10000],
        "state": issue.get("state"),
        "author": {"username": author.get("username"), "name": author.get("name")},
        "assignees": assignees,
        "labels": issue.get("labels") or [],
        "webUrl": issue.get("web_url"),
        "createdAt": issue.get("created_at"),
        "updatedAt": issue.get("updated_at"),
        "notes": notes,
    }


@conn.mcp_tool(
    name="gitlab_get_pipeline_jobs",
    domain="pipeline",
    description="Fetch GitLab CI/CD pipeline status and job summaries.",
    read_only=True,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "pipeline_id": {"type": "integer", "description": "Pipeline ID."},
            "scope": {
                "type": "string",
                "enum": list(GITLAB_JOB_SCOPES),
                "description": "Optional job status scope.",
            },
            "limit": {"type": "integer", "default": 50, "minimum": 1, "maximum": 100},
        },
        "required": ["project", "pipeline_id"],
    },
)
async def tool_get_pipeline_jobs(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    raw_pid = inp["pipeline_id"] if "pipeline_id" in inp else inp.get("pipelineId")
    pid = validate_positive_int(raw_pid, "pipeline_id")
    limit = parse_strict_int(inp.get("limit"), "limit", default=50, min_val=1, max_val=100)
    scope = parse_strict_str(inp.get("scope"), "scope", required=False, default="").lower()
    if scope and scope not in GITLAB_JOB_SCOPES:
        raise ValueError(f"Invalid job scope {scope!r}; expected one of: {', '.join(GITLAB_JOB_SCOPES)}")

    p_resp = await gitlab.get_json(f"/projects/{proj_enc}/pipelines/{pid}")
    pipeline = p_resp.data if isinstance(p_resp.data, dict) else {}

    jobs_query: Dict[str, Any] = {"per_page": limit}
    if scope:
        jobs_query["scope[]"] = scope
    jobs_resp = await gitlab.get_json(f"/projects/{proj_enc}/pipelines/{pid}/jobs", query=jobs_query)
    raw_jobs = jobs_resp.data if isinstance(jobs_resp.data, list) else []
    jobs = [
        {
            "id": j.get("id"),
            "name": j.get("name"),
            "stage": j.get("stage"),
            "status": j.get("status"),
            "failureReason": j.get("failure_reason"),
            "allowFailure": bool(j.get("allow_failure")),
            "duration": j.get("duration"),
            "webUrl": j.get("web_url"),
        }
        for j in raw_jobs
        if isinstance(j, dict)
    ]
    return {
        "project": proj_path,
        "pipeline": {
            "id": pipeline.get("id", pid),
            "status": pipeline.get("status"),
            "ref": pipeline.get("ref"),
            "sha": pipeline.get("sha"),
            "source": pipeline.get("source"),
            "duration": pipeline.get("duration"),
            "webUrl": pipeline.get("web_url"),
            "createdAt": pipeline.get("created_at"),
            "updatedAt": pipeline.get("updated_at"),
        },
        "jobs": jobs,
    }


@conn.mcp_tool(
    name="gitlab_post_comment",
    domain="note",
    description="Post a comment to a GitLab Merge Request or Issue (optionally replying to a discussion thread).",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "target_type": {"type": "string", "enum": ["mr", "issue"], "description": "Target type: 'mr' or 'issue'."},
            "iid": {"type": "integer", "description": "Merge Request or Issue IID."},
            "body": {"type": "string", "description": "Markdown comment body."},
            "discussion_id": {"type": "string", "description": "Optional discussion ID to reply within a thread."},
        },
        "required": ["project", "target_type", "iid", "body"],
    },
)
async def tool_post_comment(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    raw_kind_val = inp["target_type"] if "target_type" in inp else inp.get("targetType")
    raw_kind = parse_strict_str(raw_kind_val, "target_type", required=True).lower()
    if raw_kind in ("mr", "merge_request"):
        kind = "mr"
        resource = "merge_requests"
    elif raw_kind == "issue":
        kind = "issue"
        resource = "issues"
    else:
        raise ValueError(f"target_type must be 'mr' or 'issue', got {raw_kind!r}")
    iid = validate_positive_int(inp.get("iid"), "iid")
    body = parse_strict_str(inp.get("body"), "body", required=True)

    raw_disc = inp["discussion_id"] if "discussion_id" in inp else inp.get("discussionId")
    disc_id: Optional[str] = None
    if raw_disc is not None:
        disc_str = parse_strict_str(raw_disc, "discussion_id", required=False, default="")
        if disc_str:
            disc_id = validate_discussion_id(disc_str)

    if disc_id:
        path = f"/projects/{proj_enc}/{resource}/{iid}/discussions/{disc_id}/notes"
    else:
        path = f"/projects/{proj_enc}/{resource}/{iid}/notes"
    resp = await gitlab.post_json(path, {"body": body}, max_retries_429=1)
    note = resp.data if isinstance(resp.data, dict) else {}
    return {
        "posted": True,
        "noteId": str(note.get("id") or ""),
        "project": proj_path,
        "targetType": kind,
        "iid": iid,
        "discussionId": disc_id,
    }


@conn.mcp_tool(
    name="gitlab_create_mr",
    domain="merge_request",
    description="Create a new GitLab Merge Request.",
    read_only=False,
    destructive=False,
    input_schema={
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Project path (e.g. group/sub/repo) or numeric ID."},
            "source_branch": {"type": "string", "description": "Source branch name."},
            "target_branch": {"type": "string", "description": "Target branch name."},
            "title": {"type": "string", "description": "Merge Request title."},
            "description": {"type": "string", "description": "Optional Markdown description."},
            "draft": {"type": "boolean", "default": False, "description": "Create as Draft MR."},
        },
        "required": ["project", "source_branch", "target_branch", "title"],
    },
)
async def tool_create_mr(inp: Dict[str, Any]) -> Dict[str, Any]:
    proj_path = normalize_project_ref(inp.get("project"))
    proj_enc = encode_project(proj_path)
    raw_src = inp["source_branch"] if "source_branch" in inp else inp.get("sourceBranch")
    raw_tgt = inp["target_branch"] if "target_branch" in inp else inp.get("targetBranch")
    source_branch = parse_strict_str(raw_src, "source_branch", required=True)
    target_branch = parse_strict_str(raw_tgt, "target_branch", required=True)
    if source_branch == target_branch:
        raise ValueError("source_branch and target_branch must be different")
    title = parse_strict_str(inp.get("title"), "title", required=True)
    description = parse_strict_str(inp.get("description"), "description", required=False, default="", strip=False)
    draft = parse_strict_bool(inp.get("draft"), "draft", default=False)

    if draft and not re.match(r"^(?:draft|wip)\s*:", title, re.IGNORECASE):
        title = f"Draft: {title}"

    payload: Dict[str, Any] = {
        "source_branch": source_branch,
        "target_branch": target_branch,
        "title": title,
    }
    if description:
        payload["description"] = description

    resp = await gitlab.post_json(f"/projects/{proj_enc}/merge_requests", payload, max_retries_429=1)
    mr = resp.data if isinstance(resp.data, dict) else {}
    return {
        "created": True,
        "project": proj_path,
        "iid": mr.get("iid"),
        "title": mr.get("title"),
        "state": mr.get("state"),
        "draft": bool(mr.get("draft", draft)),
        "sourceBranch": mr.get("source_branch", source_branch),
        "targetBranch": mr.get("target_branch", target_branch),
        "webUrl": mr.get("web_url"),
    }


# ---------- Background Polling Loop ----------

_poll_task: Optional[asyncio.Task[None]] = None


async def _sleep_interruptible(seconds: float) -> None:
    stop_ev = _get_stop_event()
    try:
        await asyncio.wait_for(stop_ev.wait(), timeout=max(0.1, seconds))
    except asyncio.TimeoutError:
        pass


async def _wait_stop_or_wake(seconds: float) -> bool:
    """Sleep up to `seconds`, waking immediately on connector stop or watch-rule updates."""
    global _poll_wake_pending
    wake_ev = _get_poll_wake_event()
    stop_ev = _get_stop_event()
    if _poll_wake_pending or wake_ev.is_set():
        _poll_wake_pending = False
        wake_ev.clear()
        return True
    if stop_ev.is_set():
        return False
    stop_task = asyncio.create_task(stop_ev.wait())
    wake_task = asyncio.create_task(wake_ev.wait())
    try:
        done, pending = await asyncio.wait(
            {stop_task, wake_task},
            timeout=max(0.1, seconds),
            return_when=asyncio.FIRST_COMPLETED,
        )
        for t in pending:
            t.cancel()
        if pending:
            await asyncio.gather(*pending, return_exceptions=True)
        if wake_task in done and not stop_ev.is_set():
            _poll_wake_pending = False
            wake_ev.clear()
            return True
        return False
    finally:
        for t in (stop_task, wake_task):
            if not t.done():
                t.cancel()


async def gitlab_poll_loop() -> None:
    raw_secrets = _raw_secrets_from_cfg(gitlab._config_override)
    try:
        cfg = gitlab.load_config()
    except ValueError as exc:
        await status_aggregator.set_component("poll", "error", redact_sensitive(str(exc), raw_secrets))
        return

    if not cfg.token:
        await status_aggregator.set_component(
            "poll",
            "degraded",
            "Configure GitLab baseUrl and access token to start polling",
        )
        return

    backoff = 2.0
    while not _get_stop_event().is_set():
        cfg = gitlab.load_config()
        try:
            await poller.poll_once()
            backoff = 2.0
            detail = f"GitLab connected (@{poller.self_username or 'ready'})"
            await status_aggregator.set_component("poll", "ok", detail)
            await _wait_stop_or_wake(float(cfg.poll_interval_sec))
        except GitLabHttpError as exc:
            safe_err = redact_sensitive(str(exc), cfg.secrets())
            sys.stderr.write(f"[gitlab] poll HTTP error: {safe_err}\n")
            sys.stderr.flush()
            if exc.status_code == 429:
                wait_sec = float(exc.retry_after_sec) if exc.retry_after_sec is not None else backoff
                backoff = min(backoff * 2.0, 300.0)
                with contextlib.suppress(Exception):
                    await status_aggregator.set_component(
                        "poll",
                        "degraded",
                        f"GitLab rate limited; retrying in {int(wait_sec)}s",
                    )
                await _sleep_interruptible(wait_sec)
            elif exc.status_code in (401, 403):
                with contextlib.suppress(Exception):
                    await status_aggregator.set_component(
                        "poll",
                        "error",
                        f"GitLab authentication error: {safe_err[:140]}",
                    )
                await _sleep_interruptible(min(300.0, float(cfg.poll_interval_sec) * 2.0))
            else:
                with contextlib.suppress(Exception):
                    await status_aggregator.set_component(
                        "poll",
                        "degraded",
                        f"GitLab API error: {safe_err[:140]}",
                    )
                await _sleep_interruptible(backoff)
                backoff = min(backoff * 2.0, 120.0)
        except Exception as exc:
            safe_err = redact_sensitive(str(exc), cfg.secrets())
            sys.stderr.write(f"[gitlab] poll error: {safe_err}\n")
            sys.stderr.flush()
            with contextlib.suppress(Exception):
                await status_aggregator.set_component(
                    "poll",
                    "degraded",
                    f"GitLab poll error: {safe_err[:140]}",
                )
            await _sleep_interruptible(backoff)
            backoff = min(backoff * 2.0, 120.0)


@conn.on_ready
async def on_ready() -> None:
    global _poll_task
    # Clear dedup cache so a reconnected/restarted daemon always receives current aggregated status
    # while keeping existing `_states` (e.g. a warm upstream MCP bridge).
    status_aggregator._last_reported = None
    await start_mcp_bridge()
    if status_aggregator._last_reported is None and status_aggregator._states:
        comp, (st, dt) = next(iter(status_aggregator._states.items()))
        await status_aggregator.set_component(comp, st, dt)
    if _poll_task is not None and not _poll_task.done():
        return
    _poll_task = conn._spawn_task(gitlab_poll_loop())


# ---------- CLI `--check-config` Mode ----------


def check_config_result(config: Optional[Dict[str, Any]] = None) -> Tuple[int, Dict[str, Any]]:
    """Validate configuration and verify GitLab token + configured projects synchronously.

    SECURITY: Never spawns or executes `externalMcpCommand` during `--check-config`.
    """
    cfg_raw = config if config is not None else (conn.config if isinstance(conn.config, dict) else {})
    raw_secrets = _raw_secrets_from_cfg(cfg_raw)
    try:
        cfg = GitLabConfig.from_dict(cfg_raw)
    except ValueError as exc:
        return 1, {"ok": False, "error": redact_sensitive(str(exc), raw_secrets)}

    if not cfg.token:
        return 1, {"ok": False, "error": "Access token is required"}

    secrets_tuple = cfg.secrets()

    try:
        _ = _build_ssl_context(cfg.ca_bundle_path or None)
    except ValueError as exc:
        return 1, {"ok": False, "error": redact_sensitive(str(exc), secrets_tuple)}

    ext_cmd_checked = ""
    if cfg.mcp_mode == "external":
        ext_cmd = cfg.external_mcp_command or DEFAULT_EXTERNAL_MCP_COMMAND
        if os.path.isabs(ext_cmd):
            if not os.path.isfile(ext_cmd):
                found_exe = None
            elif os.name != "nt" and not os.access(ext_cmd, os.X_OK):
                return 1, {
                    "ok": False,
                    "error": (
                        f"External MCP executable {ext_cmd!r} is not executable (missing execute permission). "
                        "Grant execute permission (chmod +x) or point externalMcpCommand to a runnable executable."
                    ),
                }
            else:
                found_exe = ext_cmd
        else:
            found_exe = shutil.which(ext_cmd)
        if not found_exe:
            return 1, {
                "ok": False,
                "error": (
                    f"External MCP executable {ext_cmd!r} not found on PATH. "
                    "Install Node.js/npx (or set externalMcpCommand to an installed executable path), "
                    "or switch mcpMode to 'builtin'."
                ),
            }
        ext_cmd_checked = ext_cmd
    elif cfg.mcp_mode == "native":
        if not cfg.mcp_token:
            return 1, {
                "ok": False,
                "error": (
                    "mcpMode='native' requires mcpToken (GitLab OAuth or Fine-Grained PAT with 'mcp' scope). "
                    "Standard REST 'api' tokens are rejected with HTTP 403 by /api/v4/mcp. "
                    "Configure mcpToken or switch mcpMode to 'builtin' or 'external'."
                ),
            }

    deadline = time.monotonic() + CHECK_CONFIG_TIMEOUT_SEC
    check_client = GitLabClient(config_override=cfg_raw)

    remaining = deadline - time.monotonic()
    if remaining <= 0.05:
        return 1, {"ok": False, "error": "Configuration check timed out before contacting GitLab API"}

    try:
        user_resp = check_client._http_sync(
            cfg,
            "GET",
            "/user",
            timeout=remaining,
        )
    except GitLabHttpError as exc:
        safe_err = redact_sensitive(str(exc), secrets_tuple)
        if exc.status_code == 401:
            return 1, {"ok": False, "error": f"GitLab rejected credentials (HTTP 401): {safe_err}"}
        if exc.status_code == 403:
            return 1, {"ok": False, "error": f"GitLab token lacks required API scope (HTTP 403): {safe_err}"}
        return 1, {"ok": False, "error": safe_err}
    except Exception as exc:
        return 1, {"ok": False, "error": redact_sensitive(str(exc), secrets_tuple)}

    user = user_resp.data if isinstance(user_resp.data, dict) else {}
    username = str(user.get("username") or "").strip()
    if not username and user.get("id") is None:
        return 1, {"ok": False, "error": "Unexpected response from GitLab /api/v4/user endpoint"}

    for proj in cfg.projects:
        remaining = deadline - time.monotonic()
        if remaining <= 0.05:
            return 1, {
                "ok": False,
                "error": f"Configuration check timed out before verifying project '{proj}'",
            }
        proj_enc = encode_project(proj)
        try:
            proj_resp = check_client._http_sync(
                cfg,
                "GET",
                f"/projects/{proj_enc}",
                timeout=remaining,
            )
            if not isinstance(proj_resp.data, dict) or proj_resp.data.get("id") is None:
                return 1, {"ok": False, "error": f"Unexpected response verifying project '{proj}'"}
        except GitLabHttpError as exc:
            safe_err = redact_sensitive(str(exc), secrets_tuple)
            return 1, {
                "ok": False,
                "error": f"Configured project '{proj}' could not be accessed: {safe_err}",
            }
        except Exception as exc:
            return 1, {
                "ok": False,
                "error": f"Failed to verify project '{proj}': {redact_sensitive(str(exc), secrets_tuple)}",
            }

    label = username or str(user.get("id"))
    detail = f"Authenticated as @{label}"
    if cfg.projects:
        detail = f"{detail} ({len(cfg.projects)} project(s) verified)"
    if cfg.mcp_mode == "external":
        detail = f"{detail}; external MCP executable ready ({ext_cmd_checked})"
    elif cfg.mcp_mode == "native":
        detail = f"{detail}; native MCP token configured (gitlab_native)"
    return 0, {"ok": True, "detail": detail}


def _check_config() -> int:
    code, result = check_config_result()
    print(json.dumps(result, ensure_ascii=False))
    return code


if __name__ == "__main__":
    if "--check-config" in sys.argv:
        raise SystemExit(_check_config())
    asyncio.run(conn.run())
