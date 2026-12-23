"""Zero-dependency Reusable Upstream MCP Federation Bridge for Yi Console YCP v1.0 Connectors.

Provides:
- `StdioMcpUpstream`: warm long-lived child MCP subprocess over stdin/stdout with 8 MiB line framing,
  OS-level parent-death process-tree cleanup (Windows Job Object KILL_ON_JOB_CLOSE via ctypes;
  Linux pre-resolved PR_SET_PDEATHSIG + process groups), async stderr draining (prevents Windows
  4 KiB pipe deadlocks), strict allowlisted environment isolation (never leaks YCP_TOKEN), and
  in-memory cached `tools/list`.
- `HttpMcpUpstream`: remote Streamable HTTP MCP client supporting JSON and SSE (`text/event-stream`),
  `Mcp-Session-Id` lifecycle with automatic 404 session recovery, custom CA bundles, and strict
  3xx redirect rejection so Bearer tokens never leak.
- `McpBridgeManager`: background non-blocking warmup, secondary loopback route mounting (`/mcp/upstream`)
  under a dedicated server name (`gitlab_ext`, `gitlab_native`, `jira_ext`), debounced crash recovery,
  verbatim `RawMcpToolResult` pass-through, and risk-annotation normalization.
- `StatusAggregator`: merges polling and MCP bridge health states so healthy poll cycles never
  clobber a degraded upstream bridge warning.
"""

from __future__ import annotations

import asyncio
import contextlib
import ctypes
import ipaddress
import json
import os
import re
import shlex
import shutil
import signal
import ssl
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import deque
from dataclasses import dataclass
from typing import Any, Awaitable, Callable, Dict, Iterable, List, Optional, Sequence, Set, Tuple

from yi_connector import (
    MCP_PROTOCOL_VERSION,
    McpToolSpec,
    RawMcpToolResult,
    YcpConnector,
)

MAX_STDIO_LINE_BYTES = 8 * 1024 * 1024
MAX_HTTP_RESPONSE_BYTES = 8 * 1024 * 1024
MAX_TOOLS_LIST_PAGES = 20
MAX_STDERR_RING_LINES = 25
DEFAULT_WARMUP_TIMEOUT_SEC = 150.0
DEFAULT_CALL_TIMEOUT_SEC = 55.0
DEFAULT_HTTP_TIMEOUT_SEC = 30.0
DEFAULT_MAX_TOOLS = 200

_CONTROL_CHAR_RE = re.compile(r"[\x00-\x1f\x7f]")
_WINDOWS_CMD_META_RE = re.compile(r"[&|<>^%!\r\n]")
_DESTRUCTIVE_TOOL_NAME_RE = re.compile(
    r"(?:^|[_-])(?:delete|remove|destroy|purge|drop|revoke|force[_-]?push|force[_-]?delete)(?:$|[_-])",
    re.IGNORECASE,
)
_ALLOWED_ANNOTATION_KEYS = frozenset({
    "title",
    "readOnlyHint",
    "destructiveHint",
    "idempotentHint",
    "openWorldHint",
})
_DOMAIN_ANNOTATION_KEYS = frozenset({"yiDomain", "domain", "category"})

# Strict allowlist of non-secret OS / runtime / proxy env keys safe to pass to third-party stdio MCP servers.
_SAFE_ENV_EXACT = frozenset({
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "SystemRoot",
    "COMSPEC",
    "ComSpec",
    "WINDIR",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "NODE_OPTIONS",
    "NODE_PATH",
})
_SAFE_ENV_PREFIXES = ("UV_", "NPM_CONFIG_", "npm_config_", "PIP_")
_FORBIDDEN_ENV_PREFIXES = ("YCP_", "YI_")


# ---------- Pre-Resolved OS Parent-Death Primitives ----------

_LINUX_PRCTL: Any = None
_PR_SET_PDEATHSIG = 1
if sys.platform.startswith("linux"):
    try:
        _libc = ctypes.CDLL(None)
        _prctl_fn = getattr(_libc, "prctl", None)
        if _prctl_fn is not None:
            _prctl_fn.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
            _prctl_fn.restype = ctypes.c_int
            _LINUX_PRCTL = _prctl_fn
    except Exception:
        _LINUX_PRCTL = None


class _WindowsJobObject:
    """Zero-dependency Windows Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.

    When the parent connector Python process is hard-killed (TerminateProcess), the Windows kernel
    automatically closes the Job Object handle and terminates the entire child process tree
    (e.g. npx.cmd -> cmd.exe -> node.exe or uvx.exe -> python.exe).
    """

    def __init__(self) -> None:
        self._handle: int = 0
        self._kernel32: Any = None
        if sys.platform != "win32":
            return
        try:
            import ctypes.wintypes as wt

            k32 = ctypes.WinDLL("kernel32", use_last_error=True)
            k32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wt.LPCWSTR]
            k32.CreateJobObjectW.restype = wt.HANDLE
            k32.SetInformationJobObject.argtypes = [wt.HANDLE, ctypes.c_int, ctypes.c_void_p, wt.DWORD]
            k32.SetInformationJobObject.restype = wt.BOOL
            k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
            k32.OpenProcess.restype = wt.HANDLE
            k32.AssignProcessToJobObject.argtypes = [wt.HANDLE, wt.HANDLE]
            k32.AssignProcessToJobObject.restype = wt.BOOL
            k32.CloseHandle.argtypes = [wt.HANDLE]
            k32.CloseHandle.restype = wt.BOOL

            class _JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
                _fields_ = [
                    ("PerProcessUserTimeLimit", ctypes.c_int64),
                    ("PerJobUserTimeLimit", ctypes.c_int64),
                    ("LimitFlags", wt.DWORD),
                    ("MinimumWorkingSetSize", ctypes.c_size_t),
                    ("MaximumWorkingSetSize", ctypes.c_size_t),
                    ("ActiveProcessLimit", wt.DWORD),
                    ("Affinity", ctypes.c_size_t),
                    ("PriorityClass", wt.DWORD),
                    ("SchedulingClass", wt.DWORD),
                ]

            class _IO_COUNTERS(ctypes.Structure):
                _fields_ = [
                    ("ReadOperationCount", ctypes.c_uint64),
                    ("WriteOperationCount", ctypes.c_uint64),
                    ("OtherOperationCount", ctypes.c_uint64),
                    ("ReadTransferCount", ctypes.c_uint64),
                    ("WriteTransferCount", ctypes.c_uint64),
                    ("OtherTransferCount", ctypes.c_uint64),
                ]

            class _JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
                _fields_ = [
                    ("BasicLimitInformation", _JOBOBJECT_BASIC_LIMIT_INFORMATION),
                    ("IoInfo", _IO_COUNTERS),
                    ("ProcessMemoryLimit", ctypes.c_size_t),
                    ("JobMemoryLimit", ctypes.c_size_t),
                    ("PeakProcessMemoryUsed", ctypes.c_size_t),
                    ("PeakJobMemoryUsed", ctypes.c_size_t),
                ]

            handle = k32.CreateJobObjectW(None, None)
            if not handle:
                err = ctypes.get_last_error()
                sys.stderr.write(f"[mcp-bridge] warning: CreateJobObjectW failed (winerr={err})\n")
                sys.stderr.flush()
                return

            info = _JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
            # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000
            info.BasicLimitInformation.LimitFlags = 0x2000
            # JobObjectExtendedLimitInformation = 9
            ok = k32.SetInformationJobObject(handle, 9, ctypes.byref(info), ctypes.sizeof(info))
            if not ok:
                err = ctypes.get_last_error()
                k32.CloseHandle(handle)
                sys.stderr.write(
                    f"[mcp-bridge] warning: SetInformationJobObject failed (winerr={err}, sizeof={ctypes.sizeof(info)})\n"
                )
                sys.stderr.flush()
                return

            self._kernel32 = k32
            self._handle = int(handle)
        except Exception as exc:
            sys.stderr.write(f"[mcp-bridge] warning: failed to initialize Windows Job Object: {exc}\n")
            sys.stderr.flush()

    def assign_pid(self, pid: int) -> bool:
        if sys.platform != "win32" or not self._handle or self._kernel32 is None or pid <= 0:
            return False
        # PROCESS_SET_QUOTA (0x0100) | PROCESS_TERMINATE (0x0001)
        proc_handle = self._kernel32.OpenProcess(0x0101, False, int(pid))
        if not proc_handle:
            err = ctypes.get_last_error()
            sys.stderr.write(f"[mcp-bridge] warning: OpenProcess(pid={pid}) failed for Job Object (winerr={err})\n")
            sys.stderr.flush()
            return False
        try:
            ok = self._kernel32.AssignProcessToJobObject(self._handle, proc_handle)
            if not ok:
                err = ctypes.get_last_error()
                sys.stderr.write(
                    f"[mcp-bridge] warning: AssignProcessToJobObject(pid={pid}) failed (winerr={err})\n"
                )
                sys.stderr.flush()
                return False
            return True
        finally:
            self._kernel32.CloseHandle(proc_handle)

    def close(self) -> None:
        handle = self._handle
        k32 = self._kernel32
        self._handle = 0
        self._kernel32 = None
        if handle and k32 is not None:
            with contextlib.suppress(Exception):
                k32.CloseHandle(handle)


def _make_linux_preexec(parent_pid: int) -> Optional[Callable[[], None]]:
    if not sys.platform.startswith("linux") or _LINUX_PRCTL is None:
        return None

    def _preexec() -> None:
        # Start a new process group for clean killpg shutdown, then bind death signal to parent PID.
        with contextlib.suppress(Exception):
            os.setsid()
        _LINUX_PRCTL(_PR_SET_PDEATHSIG, signal.SIGKILL, 0, 0, 0)
        # Close the fork-to-prctl race window: if parent already died, exit immediately.
        if os.getppid() != parent_pid:
            os._exit(1)

    return _preexec


# ---------- CLI Argument, Environment, URL & Annotation Helpers ----------


def validate_cli_command(raw: Any, field_name: str = "externalMcpCommand") -> str:
    """Validate an executable command name or path (rejects control chars)."""
    if raw is None:
        return ""
    if not isinstance(raw, str):
        raise ValueError(f"{field_name} must be a string")
    val = raw.strip()
    if not val:
        return ""
    if _CONTROL_CHAR_RE.search(val):
        raise ValueError(f"{field_name} contains forbidden control characters")
    return val


def validate_windows_batch_args(
    executable: str,
    args: Sequence[str],
    *,
    platform: Optional[str] = None,
) -> None:
    """Reject cmd.exe metacharacters when invoking `.cmd`/`.bat` wrappers on Windows (BatBadBut mitigation)."""
    plat = sys.platform if platform is None else platform
    if plat != "win32":
        return
    low = str(executable or "").strip().rstrip(". ").lower()
    if not (low.endswith(".cmd") or low.endswith(".bat")):
        return
    exe_label = str(executable).replace("\\", "/").rsplit("/", 1)[-1]
    for arg in args:
        if _WINDOWS_CMD_META_RE.search(str(arg)):
            raise ValueError(
                f"Refusing to pass shell metacharacters to Windows batch wrapper {exe_label!r}"
            )


def parse_cli_args(raw: Any, field_name: str = "externalMcpArgs", *, is_windows: Optional[bool] = None) -> List[str]:
    """Parse CLI args from a JSON array string, list of strings, or shell-style string.

    Preserves Windows backslashes (e.g. `C:\\path\\to\\server.js`) by using `posix=False`
    on Windows and stripping matched outer quotes.
    """
    if raw is None:
        return []
    win = (os.name == "nt") if is_windows is None else bool(is_windows)
    items: List[str] = []
    if isinstance(raw, (list, tuple)):
        for elem in raw:
            if not isinstance(elem, str):
                raise ValueError(f"{field_name} elements must be strings")
            if _CONTROL_CHAR_RE.search(elem):
                raise ValueError(f"{field_name} contains forbidden control characters")
            items.append(elem)
        return items
    if not isinstance(raw, str):
        raise ValueError(f"{field_name} must be a string or list of strings")
    stripped = raw.strip()
    if not stripped:
        return []
    if _CONTROL_CHAR_RE.search(stripped):
        raise ValueError(f"{field_name} contains forbidden control characters")
    if stripped.startswith("["):
        try:
            parsed = json.loads(stripped)
        except Exception as exc:
            raise ValueError(f"Invalid JSON array in {field_name}: {exc}") from exc
        if not isinstance(parsed, list) or not all(isinstance(x, str) for x in parsed):
            raise ValueError(f"{field_name} JSON value must be an array of strings")
        for x in parsed:
            if _CONTROL_CHAR_RE.search(x):
                raise ValueError(f"{field_name} contains forbidden control characters")
        return list(parsed)

    try:
        tokens = shlex.split(stripped, posix=not win)
    except ValueError as exc:
        raise ValueError(f"Invalid argument syntax in {field_name}: {exc}") from exc
    if win:
        cleaned: List[str] = []
        for tok in tokens:
            if len(tok) >= 2 and ((tok[0] == '"' and tok[-1] == '"') or (tok[0] == "'" and tok[-1] == "'")):
                cleaned.append(tok[1:-1])
            else:
                cleaned.append(tok)
        return cleaned
    return tokens


def build_sanitized_subprocess_env(
    extra_env: Optional[Dict[str, str]] = None,
    *,
    ca_bundle_path: str = "",
    include_node_ca: bool = False,
    base_env: Optional[Dict[str, str]] = None,
) -> Dict[str, str]:
    """Build a strict allowlisted environment for third-party stdio MCP servers.

    Explicitly strips host Yi Console credentials (`YCP_*`, `YI_*`) while preserving Windows/POSIX
    runtime paths, proxy settings, and package-manager caches.
    """
    source = base_env if base_env is not None else os.environ
    env: Dict[str, str] = {}
    for k, v in source.items():
        if not isinstance(k, str) or not isinstance(v, str):
            continue
        k_up = k.upper()
        if any(k_up.startswith(pref) for pref in _FORBIDDEN_ENV_PREFIXES):
            continue
        if k in _SAFE_ENV_EXACT or k_up in _SAFE_ENV_EXACT or any(k.startswith(p) for p in _SAFE_ENV_PREFIXES):
            env[k] = v

    env["PYTHONUTF8"] = "1"
    clean_ca = str(ca_bundle_path or "").strip()
    if clean_ca:
        expanded_ca = os.path.expanduser(clean_ca)
        env["SSL_CERT_FILE"] = expanded_ca
        env["REQUESTS_CA_BUNDLE"] = expanded_ca
        if include_node_ca:
            env["NODE_EXTRA_CA_CERTS"] = expanded_ca

    for k, v in (extra_env or {}).items():
        if not isinstance(k, str) or not k or "=" in k or _CONTROL_CHAR_RE.search(k):
            raise ValueError(f"Invalid subprocess environment key: {k!r}")
        if any(k.upper().startswith(pref) for pref in _FORBIDDEN_ENV_PREFIXES):
            continue
        sv = str(v)
        if "\x00" in sv:
            raise ValueError(f"Invalid NUL byte in subprocess environment value for {k!r}")
        env[k] = sv
    return env


def normalize_upstream_annotations(raw_annotations: Any, tool_name: str) -> Dict[str, Any]:
    """Normalize upstream MCP ToolAnnotations for Yi Console's risk classifier.

    - Preserves all standard MCP annotation keys (`title`, `readOnlyHint`, `destructiveHint`,
      `idempotentHint`, `openWorldHint`).
    - When `readOnlyHint` is explicitly True, forces `destructiveHint: False` so `yi-agentd`'s
      `destructiveHint > readOnlyHint` precedence never misclassifies a read-only tool.
    - When `readOnlyHint` is omitted, never guesses True (stays fail-safe `write`).
    - When `destructiveHint` is omitted on a non-read-only tool with an unmistakable destructive
      verb (`delete_*`, `remove_*`, `destroy_*`, `purge_*`, etc.), sets `destructiveHint: True`.
    """
    out: Dict[str, Any] = {}
    if isinstance(raw_annotations, dict):
        for k, v in raw_annotations.items():
            if k in _ALLOWED_ANNOTATION_KEYS and v is not None:
                out[k] = v
            elif k in _DOMAIN_ANNOTATION_KEYS and isinstance(v, str):
                cleaned_dom = v.strip()
                if cleaned_dom and len(cleaned_dom) <= 64 and not _CONTROL_CHAR_RE.search(cleaned_dom):
                    out[k] = cleaned_dom

    ro = out.get("readOnlyHint")
    if ro is True:
        out["destructiveHint"] = False
        return out

    if "destructiveHint" not in out and _DESTRUCTIVE_TOOL_NAME_RE.search(str(tool_name or "")):
        out["destructiveHint"] = True
    return out


def filter_upstream_tools(
    tools: Sequence[Dict[str, Any]],
    *,
    allow_names: Optional[Iterable[str]] = None,
    deny_regex: Optional[str] = None,
    max_tools: int = DEFAULT_MAX_TOOLS,
) -> List[Dict[str, Any]]:
    """Filter upstream tools by optional allowlist, deny regex, and safety max count."""
    allow_set: Optional[Set[str]] = None
    if allow_names is not None:
        cleaned = {str(n).strip() for n in allow_names if str(n).strip()}
        if cleaned:
            allow_set = cleaned

    deny_pat: Optional[re.Pattern[str]] = None
    if deny_regex and str(deny_regex).strip():
        try:
            deny_pat = re.compile(str(deny_regex).strip())
        except re.error as exc:
            raise ValueError(f"Invalid deny regex {deny_regex!r}: {exc}") from exc

    out: List[Dict[str, Any]] = []
    seen: Set[str] = set()
    for t in tools:
        if not isinstance(t, dict):
            continue
        name = str(t.get("name") or "").strip()
        if not name or name in seen:
            continue
        if allow_set is not None and name not in allow_set:
            continue
        if deny_pat is not None and deny_pat.search(name):
            continue
        seen.add(name)
        out.append(t)
        if max_tools > 0 and len(out) >= max_tools:
            break
    return out


def _is_loopback_host(host: str) -> bool:
    h = str(host or "").strip().lower().strip("[]")
    if h == "localhost":
        return True
    try:
        return bool(ipaddress.ip_address(h).is_loopback)
    except ValueError:
        return False


def validate_upstream_http_url(raw_url: str) -> str:
    """Validate an upstream Streamable HTTP MCP URL (https:// required; http:// allowed on loopback)."""
    if not isinstance(raw_url, str) or not raw_url.strip():
        raise ValueError("Upstream MCP URL is required")
    url = raw_url.strip()
    if _CONTROL_CHAR_RE.search(url):
        raise ValueError("Upstream MCP URL contains forbidden control characters")
    parsed = urllib.parse.urlparse(url)
    scheme = (parsed.scheme or "").lower()
    host = (parsed.hostname or "").strip()
    if not host:
        raise ValueError("Upstream MCP URL must include a valid hostname")
    if scheme == "http":
        if not _is_loopback_host(host):
            raise ValueError("Upstream MCP URL must use https:// for non-loopback hosts")
    elif scheme != "https":
        raise ValueError(f"Upstream MCP URL must use https:// (got {scheme!r})")
    if parsed.username or parsed.password or "@" in parsed.netloc or parsed.params or parsed.fragment:
        raise ValueError("Upstream MCP URL must not contain embedded credentials, params, or fragments")
    _ = parsed.port
    return url


def _build_ssl_context(ca_bundle_path: str = "") -> ssl.SSLContext:
    clean = str(ca_bundle_path or "").strip()
    if clean:
        expanded = os.path.expanduser(clean)
        if not os.path.isfile(expanded):
            raise ValueError(f"CA bundle file not found: {expanded}")
        return ssl.create_default_context(cafile=expanded)
    return ssl.create_default_context()


def _redact_secrets(text: str, secrets_to_scrub: Sequence[str]) -> str:
    out = str(text or "")
    for sec in secrets_to_scrub:
        if sec and len(sec) >= 4:
            out = out.replace(sec, "<redacted>")
    return out


# ---------- Aggregated Health Status Reporter ----------


class StatusAggregator:
    """Combines poller and MCP bridge health states so healthy polls never clobber bridge warnings."""

    _RANK = {"ok": 0, "degraded": 1, "error": 2}

    def __init__(self, connector: YcpConnector) -> None:
        self._conn = connector
        self._states: Dict[str, Tuple[str, str]] = {}
        self._last_reported: Optional[Tuple[str, str]] = None
        self._lock = asyncio.Lock()

    def reset_for_tests(self) -> None:
        self._states.clear()
        self._last_reported = None

    async def set_component(self, component: str, state: str, detail: str = "") -> None:
        norm = "ok" if state in ("ok", "healthy", "") else ("error" if state == "error" else "degraded")
        async with self._lock:
            self._states[component] = (norm, str(detail or "").strip())
            combined_state, combined_detail = self._compute()
            if self._last_reported == (combined_state, combined_detail):
                return
            try:
                await self._conn.report_status(combined_state, combined_detail)
                self._last_reported = (combined_state, combined_detail)
            except Exception:
                pass

    async def clear_component(self, component: str) -> None:
        async with self._lock:
            if component not in self._states:
                return
            del self._states[component]
            if not self._states:
                self._last_reported = None
                return
            combined_state, combined_detail = self._compute()
            if self._last_reported == (combined_state, combined_detail):
                return
            try:
                await self._conn.report_status(combined_state, combined_detail)
                self._last_reported = (combined_state, combined_detail)
            except Exception:
                pass

    def _compute(self) -> Tuple[str, str]:
        worst = "ok"
        parts: List[str] = []
        # Deterministic ordering: primary poller first, then bridge and any other components.
        ordered_keys = sorted(self._states.keys(), key=lambda k: (0 if k == "poll" else (1 if k == "bridge" else 2), k))
        for k in ordered_keys:
            st, dt = self._states[k]
            if self._RANK.get(st, 1) > self._RANK.get(worst, 0):
                worst = st
            if dt:
                parts.append(dt)
        return worst, " | ".join(parts)[:300]


# ---------- Warm Persistent Stdio MCP Upstream ----------


class StdioMcpUpstream:
    """Warm long-lived child stdio MCP server with OS parent-death cleanup and 8 MiB line framing."""

    def __init__(
        self,
        command: str,
        args: Sequence[str],
        *,
        env: Optional[Dict[str, str]] = None,
        cwd: Optional[str] = None,
        client_name: str = "yi-console-bridge",
        client_version: str = "1.0.0",
        warmup_timeout_sec: float = DEFAULT_WARMUP_TIMEOUT_SEC,
        call_timeout_sec: float = DEFAULT_CALL_TIMEOUT_SEC,
        secrets_to_scrub: Sequence[str] = (),
        on_tools_list_changed: Optional[Callable[[], Awaitable[None]]] = None,
        on_exit: Optional[Callable[[str], Awaitable[None]]] = None,
    ) -> None:
        self.command = validate_cli_command(command, "command")
        if not self.command:
            raise ValueError("Stdio MCP command is required")
        self.args = list(args)
        self.env = dict(env or {})
        self.cwd = cwd
        self.client_name = client_name
        self.client_version = client_version
        self.warmup_timeout_sec = max(5.0, float(warmup_timeout_sec))
        self.call_timeout_sec = max(5.0, float(call_timeout_sec))
        self._secrets = list(secrets_to_scrub)
        self._on_tools_list_changed = on_tools_list_changed
        self._on_exit = on_exit

        self._proc: Optional[asyncio.subprocess.Process] = None
        self._win_job: Optional[_WindowsJobObject] = None
        self._reader_task: Optional[asyncio.Task[Any]] = None
        self._stderr_task: Optional[asyncio.Task[Any]] = None
        self._callback_tasks: Set[asyncio.Task[Any]] = set()
        self._exit_tasks: Set[asyncio.Task[Any]] = set()
        self._stderr_ring: deque[str] = deque(maxlen=MAX_STDERR_RING_LINES)
        self._next_id: int = 1
        self._pending: Dict[int, asyncio.Future[Any]] = {}
        self._write_lock = asyncio.Lock()
        self._connect_lock = asyncio.Lock()
        self._cached_tools: List[Dict[str, Any]] = []
        self._closed: bool = False
        self._connected: bool = False

    @property
    def is_connected(self) -> bool:
        return self._connected and self._proc is not None and self._proc.returncode is None

    def get_cached_tools(self) -> List[Dict[str, Any]]:
        return list(self._cached_tools)

    def recent_stderr(self) -> str:
        return "\n".join(self._stderr_ring)

    def _resolve_executable(self) -> str:
        if os.path.isabs(self.command) and os.path.isfile(self.command):
            return self.command
        found = shutil.which(self.command, path=self.env.get("PATH"))
        if found:
            return found
        raise FileNotFoundError(f"Executable {self.command!r} not found in PATH")

    async def connect(self) -> List[Dict[str, Any]]:
        """Spawn child on the current asyncio event loop thread, handshake MCP, and cache `tools/list`."""
        async with self._connect_lock:
            if self.is_connected and self._cached_tools:
                return list(self._cached_tools)
            await self._teardown_process(notify_exit=False)
            self._closed = False
            self._stderr_ring.clear()

            exe = self._resolve_executable()
            validate_windows_batch_args(exe, self.args)
            kwargs: Dict[str, Any] = {
                "stdin": asyncio.subprocess.PIPE,
                "stdout": asyncio.subprocess.PIPE,
                "stderr": asyncio.subprocess.PIPE,
                "env": self.env,
                "limit": MAX_STDIO_LINE_BYTES,
            }
            if self.cwd:
                kwargs["cwd"] = self.cwd
            if sys.platform == "win32":
                # CREATE_NO_WINDOW prevents console flashes on desktop Windows.
                kwargs["creationflags"] = 0x08000000
            elif sys.platform.startswith("linux"):
                preexec = _make_linux_preexec(os.getpid())
                if preexec is not None:
                    kwargs["preexec_fn"] = preexec
                else:
                    kwargs["start_new_session"] = True
            else:
                kwargs["start_new_session"] = True

            proc = await asyncio.create_subprocess_exec(exe, *self.args, **kwargs)
            self._proc = proc

            try:
                if sys.platform == "win32":
                    job = _WindowsJobObject()
                    if job.assign_pid(proc.pid):
                        self._win_job = job
                    else:
                        job.close()

                self._reader_task = asyncio.create_task(self._stdout_loop(proc))
                self._stderr_task = asyncio.create_task(self._stderr_loop(proc))

                await self._rpc(
                    "initialize",
                    {
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {},
                        "clientInfo": {"name": self.client_name, "version": self.client_version},
                    },
                    timeout=self.warmup_timeout_sec,
                )
                await self._send_notification("notifications/initialized", {})
                tools = await self._fetch_all_tools(timeout=min(self.warmup_timeout_sec, 60.0))
                self._cached_tools = tools
                self._connected = True
                return list(tools)
            except BaseException:
                await self._teardown_process(notify_exit=False)
                raise

    async def refresh_tools(self) -> List[Dict[str, Any]]:
        if self._closed:
            raise ConnectionError("Stdio MCP upstream is closed")
        if not self.is_connected:
            return await self.connect()
        tools = await self._fetch_all_tools(timeout=self.call_timeout_sec)
        self._cached_tools = tools
        return list(tools)

    async def call_tool(self, name: str, arguments: Dict[str, Any]) -> RawMcpToolResult:
        """Invoke `tools/call` on the warm subprocess (with 1 transparent reconnect if exited)."""
        if self._closed:
            raise ConnectionError("Stdio MCP upstream is closed")
        if not self.is_connected:
            await self.connect()
        try:
            res = await self._rpc(
                "tools/call",
                {"name": name, "arguments": arguments if isinstance(arguments, dict) else {}},
                timeout=self.call_timeout_sec,
            )
        except ConnectionError:
            if self._closed:
                raise
            await self.connect()
            res = await self._rpc(
                "tools/call",
                {"name": name, "arguments": arguments if isinstance(arguments, dict) else {}},
                timeout=self.call_timeout_sec,
            )
        if not isinstance(res, dict):
            res = {"content": [{"type": "text", "text": json.dumps(res, ensure_ascii=False)}], "isError": False}
        return RawMcpToolResult(res)

    async def _fetch_all_tools(self, *, timeout: float) -> List[Dict[str, Any]]:
        all_tools: List[Dict[str, Any]] = []
        cursor: Optional[str] = None
        seen_cursors: Set[str] = set()
        for _page in range(MAX_TOOLS_LIST_PAGES):
            params: Dict[str, Any] = {"cursor": cursor} if cursor else {}
            res = await self._rpc("tools/list", params, timeout=timeout)
            if not isinstance(res, dict):
                break
            batch = res.get("tools")
            if isinstance(batch, list):
                for item in batch:
                    if isinstance(item, dict) and item.get("name"):
                        all_tools.append(item)
            next_cur = res.get("nextCursor")
            if isinstance(next_cur, str) and next_cur and next_cur not in seen_cursors:
                seen_cursors.add(next_cur)
                cursor = next_cur
            else:
                break
        return all_tools

    async def _send_notification(self, method: str, params: Dict[str, Any]) -> None:
        proc = self._proc
        if proc is None or proc.stdin is None or proc.returncode is not None:
            raise ConnectionError("Stdio MCP subprocess is not running")
        line = (json.dumps({"jsonrpc": "2.0", "method": method, "params": params}, ensure_ascii=False) + "\n").encode(
            "utf-8"
        )
        async with self._write_lock:
            proc.stdin.write(line)
            await proc.stdin.drain()

    async def _rpc(self, method: str, params: Dict[str, Any], *, timeout: float) -> Any:
        proc = self._proc
        if proc is None or proc.stdin is None or proc.returncode is not None:
            raise ConnectionError("Stdio MCP subprocess is not running")
        rid = self._next_id
        self._next_id += 1
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[Any] = loop.create_future()
        self._pending[rid] = fut
        frame = (
            json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}, ensure_ascii=False) + "\n"
        ).encode("utf-8")
        try:
            async with self._write_lock:
                if proc.stdin is None or proc.returncode is not None:
                    raise ConnectionError("Stdio MCP subprocess exited before write")
                proc.stdin.write(frame)
                await proc.stdin.drain()
            return await asyncio.wait_for(fut, timeout=timeout)
        except asyncio.TimeoutError:
            tail = self.recent_stderr()
            extra = f" (stderr: {tail[-240:]})" if tail else ""
            raise TimeoutError(f"Stdio MCP `{method}` timed out after {timeout:.0f}s{extra}") from None
        finally:
            self._pending.pop(rid, None)

    def _fail_all_pending(self, exc: Exception) -> None:
        futs = list(self._pending.values())
        self._pending.clear()
        for fut in futs:
            if not fut.done():
                fut.set_exception(exc)

    def _spawn_callback_task(self, coro: Awaitable[Any]) -> None:
        task = asyncio.create_task(coro)  # type: ignore[arg-type]
        self._callback_tasks.add(task)
        task.add_done_callback(self._callback_tasks.discard)

    def _spawn_exit_task(self, coro: Awaitable[Any]) -> None:
        task = asyncio.create_task(coro)  # type: ignore[arg-type]
        self._exit_tasks.add(task)
        task.add_done_callback(self._exit_tasks.discard)

    async def _send_raw_json(self, obj: Dict[str, Any]) -> None:
        proc = self._proc
        if proc is None or proc.stdin is None or proc.returncode is not None:
            return
        line = (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8")
        try:
            async with self._write_lock:
                if proc.stdin is None or proc.returncode is not None:
                    return
                proc.stdin.write(line)
                await proc.stdin.drain()
        except Exception:
            pass

    async def _stdout_loop(self, proc: asyncio.subprocess.Process) -> None:
        assert proc.stdout is not None
        exit_reason = "Stdio MCP subprocess stdout closed"
        cancelled = False
        oversized_line = False
        try:
            while True:
                try:
                    raw = await proc.stdout.readline()
                except ValueError as line_exc:
                    # Line exceeded 8 MiB limit -> fail safely and terminate runaway child process.
                    exit_reason = f"Stdio MCP line exceeded {MAX_STDIO_LINE_BYTES} bytes: {line_exc}"
                    oversized_line = True
                    break
                if not raw:
                    break
                text = raw.decode("utf-8", errors="replace").strip()
                if not text or not text.startswith("{"):
                    continue
                try:
                    msg = json.loads(text)
                except Exception:
                    continue
                if not isinstance(msg, dict):
                    continue
                if "id" in msg and "method" not in msg:
                    rid = msg.get("id")
                    fut = self._pending.get(rid)
                    if fut is not None and not fut.done():
                        if "error" in msg and msg["error"] is not None:
                            err = msg["error"]
                            emsg = err.get("message") if isinstance(err, dict) else str(err)
                            fut.set_exception(RuntimeError(_redact_secrets(str(emsg), self._secrets)))
                        else:
                            fut.set_result(msg.get("result"))
                elif "id" in msg and isinstance(msg.get("method"), str):
                    # Answer server-to-client JSON-RPC requests (`ping`, etc.) so upstreams never stall.
                    req_id = msg.get("id")
                    req_method = str(msg.get("method"))
                    if req_method == "ping":
                        self._spawn_callback_task(
                            self._send_raw_json({"jsonrpc": "2.0", "id": req_id, "result": {}})
                        )
                    else:
                        self._spawn_callback_task(
                            self._send_raw_json(
                                {
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": {"code": -32601, "message": f"Method not found: {req_method}"},
                                }
                            )
                        )
                elif msg.get("method") == "notifications/tools/list_changed":
                    if self._on_tools_list_changed is not None:
                        self._spawn_callback_task(self._on_tools_list_changed())
        except asyncio.CancelledError:
            cancelled = True
            return
        except Exception as exc:
            exit_reason = _redact_secrets(f"Stdio MCP read error: {exc}", self._secrets)
        finally:
            if cancelled:
                return
            if oversized_line and proc.returncode is None:
                with contextlib.suppress(Exception):
                    if proc.stdin is not None:
                        proc.stdin.close()
                if sys.platform == "win32":
                    if self._proc is proc and self._win_job is not None:
                        job = self._win_job
                        self._win_job = None
                        with contextlib.suppress(Exception):
                            job.close()
                    else:
                        with contextlib.suppress(ProcessLookupError, PermissionError, OSError, Exception):
                            proc.terminate()
                else:
                    with contextlib.suppress(ProcessLookupError, PermissionError, OSError):
                        os.killpg(proc.pid, signal.SIGTERM)
                    with contextlib.suppress(ProcessLookupError, PermissionError, OSError, Exception):
                        proc.terminate()
                try:
                    await asyncio.wait_for(proc.wait(), timeout=0.5)
                except (asyncio.TimeoutError, Exception):
                    if sys.platform != "win32":
                        with contextlib.suppress(ProcessLookupError, PermissionError, OSError):
                            os.killpg(proc.pid, signal.SIGKILL)
                    with contextlib.suppress(ProcessLookupError, PermissionError, OSError, Exception):
                        proc.kill()
                    with contextlib.suppress(asyncio.TimeoutError, Exception):
                        await asyncio.wait_for(proc.wait(), timeout=1.0)
            elif proc.returncode is None:
                with contextlib.suppress(asyncio.TimeoutError, Exception):
                    await asyncio.wait_for(proc.wait(), timeout=0.5)
            # Yield briefly so _stderr_loop finishes draining final lines before composing error detail.
            await asyncio.sleep(0.02)
            rc = proc.returncode
            tail = self.recent_stderr()
            suffix = f" ({tail[-240:]})" if tail else ""
            if oversized_line:
                exit_reason = _redact_secrets(f"{exit_reason}{suffix}", self._secrets)
            elif rc is not None:
                exit_reason = _redact_secrets(f"Stdio MCP subprocess exited with code {rc}{suffix}", self._secrets)
            elif suffix:
                exit_reason = _redact_secrets(f"{exit_reason}{suffix}", self._secrets)
            was_connected = self._connected
            self._connected = False
            self._fail_all_pending(ConnectionError(exit_reason))
            if was_connected and not self._closed and self._on_exit is not None:
                self._spawn_exit_task(self._on_exit(exit_reason))

    async def _stderr_loop(self, proc: asyncio.subprocess.Process) -> None:
        assert proc.stderr is not None
        buf = bytearray()
        try:
            while True:
                chunk = await proc.stderr.read(4096)
                if not chunk:
                    break
                buf.extend(chunk)
                while True:
                    nl = buf.find(b"\n")
                    if nl == -1:
                        if len(buf) > 8192:
                            line_bytes = bytes(buf[:4096])
                            del buf[:4096]
                        else:
                            break
                    else:
                        line_bytes = bytes(buf[:nl])
                        del buf[: nl + 1]
                    line = _redact_secrets(line_bytes.decode("utf-8", errors="replace").rstrip("\r\n"), self._secrets)
                    if line:
                        self._stderr_ring.append(line[:400])
            if buf:
                line = _redact_secrets(bytes(buf).decode("utf-8", errors="replace").rstrip("\r\n"), self._secrets)
                if line:
                    self._stderr_ring.append(line[:400])
        except asyncio.CancelledError:
            return
        except Exception:
            return

    async def _teardown_process(self, *, notify_exit: bool) -> None:
        self._connected = False
        proc = self._proc
        self._proc = None
        job = self._win_job
        self._win_job = None
        rt = self._reader_task
        self._reader_task = None
        et = self._stderr_task
        self._stderr_task = None
        cb_tasks = list(self._callback_tasks)
        self._callback_tasks.clear()

        for t in (rt, et, *cb_tasks):
            if t is not None and not t.done():
                t.cancel()

        if proc is not None:
            with contextlib.suppress(Exception):
                if proc.stdin is not None:
                    proc.stdin.close()
            if proc.returncode is None:
                if sys.platform == "win32":
                    if job is not None:
                        # Closing the Job Object handle kills the entire child tree atomically.
                        job.close()
                        job = None
                        try:
                            await asyncio.wait_for(proc.wait(), timeout=1.5)
                        except (asyncio.TimeoutError, Exception):
                            with contextlib.suppress(Exception):
                                proc.kill()
                    else:
                        with contextlib.suppress(Exception):
                            proc.kill()
                else:
                    with contextlib.suppress(ProcessLookupError, PermissionError, OSError):
                        os.killpg(proc.pid, signal.SIGTERM)
                    try:
                        await asyncio.wait_for(proc.wait(), timeout=2.0)
                    except (asyncio.TimeoutError, Exception):
                        with contextlib.suppress(ProcessLookupError, PermissionError, OSError):
                            os.killpg(proc.pid, signal.SIGKILL)
            with contextlib.suppress(Exception):
                await asyncio.wait_for(proc.wait(), timeout=2.0)

        if job is not None:
            job.close()
        for t in (rt, et, *cb_tasks):
            if t is not None:
                with contextlib.suppress(BaseException):
                    await t
        self._fail_all_pending(ConnectionError("Stdio MCP subprocess closed"))
        if notify_exit and self._on_exit is not None:
            with contextlib.suppress(Exception):
                await self._on_exit("Stdio MCP subprocess closed")

    async def close(self) -> None:
        self._closed = True
        exit_tasks = list(self._exit_tasks)
        self._exit_tasks.clear()
        for t in exit_tasks:
            if not t.done():
                t.cancel()
        await self._teardown_process(notify_exit=False)
        for t in exit_tasks:
            with contextlib.suppress(BaseException):
                await t


# ---------- Remote Streamable HTTP MCP Upstream ----------


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req: Any, fp: Any, code: int, msg: Any, headers: Any, newurl: Any) -> None:
        raise urllib.error.HTTPError(req.full_url, code, f"HTTP redirect ({code}) rejected for security", headers, fp)


def parse_sse_jsonrpc_response(raw_bytes: bytes, expected_id: Optional[int]) -> Optional[Dict[str, Any]]:
    """Extract the matching JSON-RPC response object from an MCP Streamable HTTP SSE stream."""
    text = raw_bytes.decode("utf-8", errors="replace").replace("\r\n", "\n")
    data_lines: List[str] = []
    matched: Optional[Dict[str, Any]] = None
    fallback: Optional[Dict[str, Any]] = None

    def _flush() -> None:
        nonlocal matched, fallback
        if not data_lines:
            return
        payload = "\n".join(data_lines).strip()
        data_lines.clear()
        if not payload or payload == "[DONE]":
            return
        try:
            obj = json.loads(payload)
        except Exception:
            return
        if not isinstance(obj, dict) or "method" in obj:
            return
        if expected_id is not None and obj.get("id") == expected_id:
            matched = obj
        elif "result" in obj or "error" in obj:
            fallback = obj

    for line in text.split("\n"):
        if line == "":
            _flush()
            if matched is not None:
                return matched
        elif line.startswith("data:"):
            data_lines.append(line[5:].lstrip(" "))
    _flush()
    return matched if matched is not None else fallback


def _read_sse_response_streaming(resp: Any, expected_id: Optional[int]) -> Optional[Dict[str, Any]]:
    """Read an SSE HTTP response incrementally, returning immediately once the matching id event arrives."""
    total_bytes = 0
    data_lines: List[str] = []
    fallback: Optional[Dict[str, Any]] = None

    def _check_event() -> Optional[Dict[str, Any]]:
        nonlocal fallback
        if not data_lines:
            return None
        payload = "\n".join(data_lines).strip()
        data_lines.clear()
        if not payload or payload == "[DONE]":
            return None
        try:
            obj = json.loads(payload)
        except Exception:
            return None
        if not isinstance(obj, dict) or "method" in obj:
            return None
        if expected_id is not None and obj.get("id") == expected_id:
            return obj
        if "result" in obj or "error" in obj:
            fallback = obj
        return None

    while True:
        remaining = (MAX_HTTP_RESPONSE_BYTES + 1) - total_bytes
        if remaining <= 0:
            raise RuntimeError(f"Upstream MCP HTTP response exceeded {MAX_HTTP_RESPONSE_BYTES} bytes")
        line_bytes = resp.readline(remaining)
        if not line_bytes:
            break
        total_bytes += len(line_bytes)
        if total_bytes > MAX_HTTP_RESPONSE_BYTES:
            raise RuntimeError(f"Upstream MCP HTTP response exceeded {MAX_HTTP_RESPONSE_BYTES} bytes")
        line = line_bytes.decode("utf-8", errors="replace").rstrip("\r\n")
        if line == "":
            hit = _check_event()
            if hit is not None:
                return hit
        elif line.startswith("data:"):
            data_lines.append(line[5:].lstrip(" "))
    hit = _check_event()
    return hit if hit is not None else fallback


class HttpMcpUpstream:
    """Zero-dependency remote Streamable HTTP MCP client (JSON + SSE, no redirects, custom CA)."""

    def __init__(
        self,
        url: str,
        *,
        headers: Optional[Dict[str, str]] = None,
        ca_bundle_path: str = "",
        client_name: str = "yi-console-bridge",
        client_version: str = "1.0.0",
        timeout_sec: float = DEFAULT_HTTP_TIMEOUT_SEC,
        secrets_to_scrub: Sequence[str] = (),
    ) -> None:
        self.url = validate_upstream_http_url(url)
        self.headers = dict(headers or {})
        self.ca_bundle_path = ca_bundle_path
        self.client_name = client_name
        self.client_version = client_version
        self.timeout_sec = max(3.0, float(timeout_sec))
        self._secrets = list(secrets_to_scrub)

        self._session_id: Optional[str] = None
        self._protocol_version: str = MCP_PROTOCOL_VERSION
        self._next_id: int = 1
        self._cached_tools: List[Dict[str, Any]] = []
        self._connected: bool = False
        self._closed: bool = False
        self._connect_lock = asyncio.Lock()
        self._reinit_lock = asyncio.Lock()

        handlers: List[Any] = [_NoRedirectHandler()]
        if self.url.lower().startswith("https://"):
            handlers.append(urllib.request.HTTPSHandler(context=_build_ssl_context(ca_bundle_path)))
        self._opener = urllib.request.build_opener(*handlers)

    @property
    def is_connected(self) -> bool:
        return self._connected and not self._closed

    def get_cached_tools(self) -> List[Dict[str, Any]]:
        return list(self._cached_tools)

    def _post_blocking(
        self,
        body_obj: Dict[str, Any],
        *,
        expected_id: Optional[int],
        session_id: Optional[str],
        protocol_version: Optional[str],
        timeout: float,
    ) -> Tuple[int, Optional[Dict[str, Any]], Optional[str]]:
        raw_body = json.dumps(body_obj, ensure_ascii=False).encode("utf-8")
        req_headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "User-Agent": f"{self.client_name}/{self.client_version}",
        }
        req_headers.update(self.headers)
        if session_id:
            req_headers["Mcp-Session-Id"] = session_id
        if protocol_version:
            req_headers["MCP-Protocol-Version"] = protocol_version

        req = urllib.request.Request(self.url, data=raw_body, headers=req_headers, method="POST")
        try:
            with self._opener.open(req, timeout=timeout) as resp:
                status = int(getattr(resp, "status", 200))
                sid = resp.headers.get("Mcp-Session-Id")
                ctype = (resp.headers.get("Content-Type") or "").lower()
                if status in (202, 204):
                    return status, None, sid
                if "text/event-stream" in ctype:
                    parsed = _read_sse_response_streaming(resp, expected_id)
                    if parsed is None:
                        raise RuntimeError("Upstream MCP SSE response contained no matching JSON-RPC payload")
                    return status, parsed, sid
                raw = resp.read(MAX_HTTP_RESPONSE_BYTES + 1)
                if len(raw) > MAX_HTTP_RESPONSE_BYTES:
                    raise RuntimeError(f"Upstream MCP HTTP response exceeded {MAX_HTTP_RESPONSE_BYTES} bytes")
                if not raw.strip():
                    return status, None, sid
                parsed_json = json.loads(raw.decode("utf-8", errors="replace"))
                if not isinstance(parsed_json, dict):
                    raise RuntimeError("Upstream MCP returned non-object JSON payload")
                return status, parsed_json, sid
        except urllib.error.HTTPError as http_err:
            err_body = ""
            try:
                err_body = http_err.read(4096).decode("utf-8", errors="replace").strip()
            except Exception:
                pass
            finally:
                with contextlib.suppress(Exception):
                    http_err.close()
            safe_body = _redact_secrets(err_body, self._secrets)[:240]
            if http_err.code == 404 and session_id:
                return 404, None, None
            raise RuntimeError(f"Upstream MCP HTTP {http_err.code}: {safe_body or http_err.reason}") from None
        except Exception as exc:
            raise RuntimeError(_redact_secrets(str(exc), self._secrets)) from None

    def _delete_session_blocking(self, session_id: Optional[str], protocol_version: Optional[str]) -> None:
        if not session_id:
            return
        req_headers = {"User-Agent": f"{self.client_name}/{self.client_version}"}
        req_headers.update(self.headers)
        req_headers["Mcp-Session-Id"] = session_id
        if protocol_version:
            req_headers["MCP-Protocol-Version"] = protocol_version
        req = urllib.request.Request(self.url, headers=req_headers, method="DELETE")
        with contextlib.suppress(Exception):
            with self._opener.open(req, timeout=3.0):
                pass

    async def _rpc(self, method: str, params: Dict[str, Any], *, timeout: Optional[float] = None, allow_reinit: bool = True) -> Any:
        rid = self._next_id
        self._next_id += 1
        req_obj = {"jsonrpc": "2.0", "id": rid, "method": method, "params": params}
        sent_sid = None if method == "initialize" else self._session_id
        sent_pver = None if method == "initialize" else self._protocol_version
        status, resp, sid = await asyncio.to_thread(
            self._post_blocking,
            req_obj,
            expected_id=rid,
            session_id=sent_sid,
            protocol_version=sent_pver,
            timeout=timeout or self.timeout_sec,
        )
        if status == 404 and allow_reinit and method != "initialize" and sent_sid:
            # Serialize 404 session recovery so concurrent calls only re-initialize once.
            async with self._reinit_lock:
                if self._closed:
                    raise ConnectionError("HTTP MCP upstream is closed")
                if self._session_id == sent_sid:
                    await self._initialize_only()
            return await self._rpc(method, params, timeout=timeout, allow_reinit=False)
        if sid and not self._closed:
            self._session_id = sid
        if resp is None:
            raise RuntimeError(f"Upstream MCP returned empty response for {method}")
        if "error" in resp and resp["error"] is not None:
            err = resp["error"]
            emsg = err.get("message") if isinstance(err, dict) else str(err)
            raise RuntimeError(_redact_secrets(str(emsg), self._secrets))
        return resp.get("result")

    async def _initialize_only(self) -> None:
        self._session_id = None
        init_res = await self._rpc(
            "initialize",
            {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": self.client_name, "version": self.client_version},
            },
            allow_reinit=False,
        )
        if isinstance(init_res, dict):
            pv = str(init_res.get("protocolVersion") or "").strip()
            if pv:
                self._protocol_version = pv
        with contextlib.suppress(Exception):
            await asyncio.to_thread(
                self._post_blocking,
                {"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}},
                expected_id=None,
                session_id=self._session_id,
                protocol_version=self._protocol_version,
                timeout=5.0,
            )

    async def connect(self) -> List[Dict[str, Any]]:
        async with self._connect_lock:
            if self._connected and self._cached_tools and not self._closed:
                return list(self._cached_tools)
            self._closed = False
            await self._initialize_only()
            tools = await self._fetch_all_tools()
            self._cached_tools = tools
            self._connected = True
            return list(tools)

    async def refresh_tools(self) -> List[Dict[str, Any]]:
        if self._closed:
            raise ConnectionError("HTTP MCP upstream is closed")
        if not self._connected:
            return await self.connect()
        tools = await self._fetch_all_tools()
        self._cached_tools = tools
        return list(tools)

    async def _fetch_all_tools(self) -> List[Dict[str, Any]]:
        all_tools: List[Dict[str, Any]] = []
        cursor: Optional[str] = None
        seen_cursors: Set[str] = set()
        for _page in range(MAX_TOOLS_LIST_PAGES):
            params: Dict[str, Any] = {"cursor": cursor} if cursor else {}
            res = await self._rpc("tools/list", params)
            if not isinstance(res, dict):
                break
            batch = res.get("tools")
            if isinstance(batch, list):
                for item in batch:
                    if isinstance(item, dict) and item.get("name"):
                        all_tools.append(item)
            next_cur = res.get("nextCursor")
            if isinstance(next_cur, str) and next_cur and next_cur not in seen_cursors:
                seen_cursors.add(next_cur)
                cursor = next_cur
            else:
                break
        return all_tools

    async def call_tool(self, name: str, arguments: Dict[str, Any]) -> RawMcpToolResult:
        if self._closed:
            raise ConnectionError("HTTP MCP upstream is closed")
        if not self._connected:
            await self.connect()
        res = await self._rpc(
            "tools/call",
            {"name": name, "arguments": arguments if isinstance(arguments, dict) else {}},
            timeout=max(self.timeout_sec, DEFAULT_CALL_TIMEOUT_SEC),
        )
        if not isinstance(res, dict):
            res = {"content": [{"type": "text", "text": json.dumps(res, ensure_ascii=False)}], "isError": False}
        return RawMcpToolResult(res)

    async def close(self) -> None:
        self._closed = True
        self._connected = False
        sid = self._session_id
        pver = self._protocol_version
        self._session_id = None
        await asyncio.to_thread(self._delete_session_blocking, sid, pver)


# ---------- High-Level Bridge Manager (Split Server Name + Debounced Recovery) ----------


@dataclass
class BridgeRuntimeConfig:
    mode: str  # "builtin" | "external" | "native"
    upstream_server_name: str
    upstream_description: str
    route_path: str = "/mcp/upstream"
    allow_tools: Optional[List[str]] = None
    deny_regex: Optional[str] = None
    max_tools: int = DEFAULT_MAX_TOOLS
    config_fingerprint: str = ""


class McpBridgeManager:
    """Manages an optional federated upstream MCP server mounted on a separate `/mcp/upstream` route.

    - Primary built-in server (`/mcp`) stays 100% stable across warmup, reconnects, and fallback.
    - Upstream server warms up asynchronously in the background and mounts under a distinct server
      name (`gitlab_ext`, `gitlab_native`, `jira_ext`), emitting `notifications/mcp/list_changed`.
    - Brief subprocess crashes are recovered with debounced retries BEFORE unmounting or triggering
      `<connectors-updated>` churn.
    """

    _QUICK_RETRY_DELAYS = (1.0, 3.0, 8.0)

    def __init__(
        self,
        connector: YcpConnector,
        status_aggregator: Optional[StatusAggregator] = None,
        *,
        retry_delays: Optional[Sequence[float]] = None,
        domain_resolver: Optional[Callable[[str, Dict[str, Any]], Optional[str]]] = None,
    ) -> None:
        self._conn = connector
        self._status = status_aggregator
        self._retry_delays = tuple(retry_delays) if retry_delays is not None else self._QUICK_RETRY_DELAYS
        self._domain_resolver = domain_resolver
        self._cfg: Optional[BridgeRuntimeConfig] = None
        self._upstream: Optional[Any] = None  # StdioMcpUpstream | HttpMcpUpstream
        self._mode: str = "builtin"
        self._state: str = "disabled"  # disabled | warming | ready | degraded
        self._detail: str = ""
        self._tool_count: int = 0
        self._mounted: bool = False
        self._mounted_tools_signature: Optional[str] = None
        self._task: Optional[asyncio.Task[Any]] = None
        self._recover_task: Optional[asyncio.Task[Any]] = None
        self._stopped: bool = False
        self._lock = asyncio.Lock()
        self._shutdown_registered: bool = False

    def reset_for_tests(self) -> None:
        self._cfg = None
        self._upstream = None
        self._mode = "builtin"
        self._state = "disabled"
        self._detail = ""
        self._tool_count = 0
        self._mounted = False
        self._mounted_tools_signature = None
        self._stopped = False
        self._task = None
        self._recover_task = None

    def reset_builtin_state(
        self,
        mode: str = "builtin",
        state: str = "disabled",
        detail: str = "Using built-in zero-dependency MCP tools",
    ) -> None:
        """Reset manager status fields to a built-in (unmounted) state without mutating private fields."""
        self._cfg = None
        self._mode = mode
        self._state = state
        self._detail = detail
        self._tool_count = 0
        self._mounted = False
        self._mounted_tools_signature = None

    def status_summary(self) -> Dict[str, Any]:
        return {
            "mode": self._mode,
            "state": self._state,
            "mounted": self._mounted,
            "serverName": self._cfg.upstream_server_name if (self._cfg and self._mounted) else None,
            "toolCount": self._tool_count,
            "detail": self._detail,
        }

    def start_background(self, cfg: BridgeRuntimeConfig, upstream_factory: Callable[[], Any]) -> Optional[asyncio.Task[Any]]:
        """Start (or idempotently keep) background warmup for `external` or `native` upstream MCP.

        Safe to call repeatedly (for example from `@conn.on_ready` on WebSocket reconnects):
        - If already warm/warming with the exact same config, reuses the existing warm upstream.
        - If config changed or switched to `builtin`, cleanly cancels prior tasks, closes the
          previous upstream subprocess/session, and unmounts stale routes before starting fresh.
        """
        if not self._shutdown_registered:
            self._conn.on_shutdown(self.close)
            self._shutdown_registered = True

        if (
            cfg.mode != "builtin"
            and self._cfg == cfg
            and self._upstream is not None
            and self._state in ("ready", "warming")
            and not self._stopped
        ):
            if self._state == "ready" and self._mounted:
                return None
            if self._task is not None and not self._task.done():
                return self._task

        prev_task = self._task
        prev_recover = self._recover_task
        prev_upstream = self._upstream
        prev_cfg = self._cfg
        prev_mounted = self._mounted

        for t in (prev_task, prev_recover):
            if t is not None and not t.done():
                t.cancel()
        self._task = None
        self._recover_task = None
        self._upstream = None
        self._mounted = False
        self._mounted_tools_signature = None

        self._stopped = False
        self._cfg = cfg
        self._mode = cfg.mode

        if cfg.mode == "builtin":
            self._state = "disabled"
            self._detail = "Using built-in zero-dependency MCP tools"
            self._tool_count = 0
            if prev_upstream is not None or prev_mounted or prev_task is not None or prev_recover is not None:
                self._task = asyncio.create_task(
                    self._teardown_previous(prev_task, prev_recover, prev_upstream, prev_cfg, prev_mounted, clear_bridge_status=True)
                )
                return self._task
            return None

        self._state = "warming"
        self._detail = f"Warming up {cfg.upstream_server_name} ({cfg.mode})..."
        self._task = asyncio.create_task(
            self._warmup_and_mount(
                cfg,
                upstream_factory,
                prev_task=prev_task,
                prev_recover=prev_recover,
                prev_upstream=prev_upstream,
                prev_cfg=prev_cfg,
                prev_mounted=prev_mounted,
            )
        )
        return self._task

    async def _teardown_previous(
        self,
        prev_task: Optional[asyncio.Task[Any]],
        prev_recover: Optional[asyncio.Task[Any]],
        prev_upstream: Optional[Any],
        prev_cfg: Optional[BridgeRuntimeConfig],
        prev_mounted: bool,
        *,
        clear_bridge_status: bool = False,
    ) -> None:
        for t in (prev_task, prev_recover):
            if t is not None:
                with contextlib.suppress(BaseException):
                    await t
        if prev_mounted and prev_cfg is not None:
            self._conn.unmount_dynamic_mcp_route(prev_cfg.route_path)
            with contextlib.suppress(Exception):
                await self._conn.notify_mcp_changed()
        if prev_upstream is not None:
            with contextlib.suppress(Exception):
                await prev_upstream.close()
        if clear_bridge_status and self._status is not None:
            await self._status.clear_component("bridge")

    def _build_tool_specs(self, upstream: Any, raw_tools: Sequence[Dict[str, Any]], cfg: BridgeRuntimeConfig) -> Dict[str, McpToolSpec]:
        filtered = filter_upstream_tools(
            raw_tools,
            allow_names=cfg.allow_tools,
            deny_regex=cfg.deny_regex,
            max_tools=cfg.max_tools,
        )
        specs: Dict[str, McpToolSpec] = {}
        for t in filtered:
            tname = str(t.get("name") or "").strip()
            if not tname:
                continue
            desc = str(t.get("description") or "")
            schema = t.get("inputSchema")
            if not isinstance(schema, dict):
                schema = {"type": "object", "properties": {}}
            ann = normalize_upstream_annotations(t.get("annotations"), tname)
            has_explicit_domain = any(
                isinstance(ann.get(k), str) and str(ann.get(k)).strip()
                for k in ("yiDomain", "domain", "category")
            )
            if not has_explicit_domain and self._domain_resolver is not None:
                try:
                    resolved_dom = self._domain_resolver(tname, t)
                except Exception:
                    resolved_dom = None
                if isinstance(resolved_dom, str) and resolved_dom.strip():
                    ann["yiDomain"] = resolved_dom.strip()

            async def _proxy_call(arguments: Dict[str, Any], _name: str = tname, _up: Any = upstream) -> RawMcpToolResult:
                return await _up.call_tool(_name, arguments)

            specs[tname] = McpToolSpec(
                name=tname,
                description=desc,
                read_only=bool(ann.get("readOnlyHint", False)),
                destructive=bool(ann.get("destructiveHint", False)),
                input_schema=schema,
                handler=_proxy_call,
                annotations=ann,
            )
        return specs

    async def _mount_tools(self, cfg: BridgeRuntimeConfig, upstream: Any, raw_tools: Sequence[Dict[str, Any]]) -> None:
        specs = self._build_tool_specs(upstream, raw_tools, cfg)
        if not specs:
            raise RuntimeError(f"Upstream MCP server {cfg.upstream_server_name!r} exposed 0 usable tools")
        source = cfg.mode if cfg.mode in ("builtin", "external", "native") else "external"
        wire_snapshot = {
            "serverName": cfg.upstream_server_name,
            "description": cfg.upstream_description,
            "source": source,
            "tools": [specs[name].to_mcp_wire() for name in sorted(specs.keys())],
        }
        signature = json.dumps(wire_snapshot, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
        was_mounted = self._mounted
        tools_changed = (not was_mounted) or (signature != self._mounted_tools_signature)
        self._conn.mount_dynamic_mcp_route(
            cfg.route_path,
            server_name=cfg.upstream_server_name,
            description=cfg.upstream_description,
            tools=specs,
            source=source,
        )
        self._mounted = True
        self._mounted_tools_signature = signature
        self._tool_count = len(specs)
        self._state = "ready"
        self._detail = f"{cfg.upstream_server_name} ready ({len(specs)} tools)"
        if self._status is not None:
            await self._status.set_component("bridge", "ok", self._detail)
        if tools_changed:
            with contextlib.suppress(Exception):
                await self._conn.notify_mcp_changed()

    async def _unmount_and_degrade(self, cfg: BridgeRuntimeConfig, reason: str) -> None:
        was_mounted = self._mounted
        if was_mounted:
            self._conn.unmount_dynamic_mcp_route(cfg.route_path)
            self._mounted = False
        self._mounted_tools_signature = None
        self._tool_count = 0
        self._state = "degraded"
        self._detail = f"{cfg.upstream_server_name} unavailable ({reason[:160]}); using built-in tools"
        if self._status is not None:
            await self._status.set_component("bridge", "degraded", self._detail)
        if was_mounted:
            with contextlib.suppress(Exception):
                await self._conn.notify_mcp_changed()

    async def _warmup_and_mount(
        self,
        cfg: BridgeRuntimeConfig,
        upstream_factory: Callable[[], Any],
        *,
        prev_task: Optional[asyncio.Task[Any]] = None,
        prev_recover: Optional[asyncio.Task[Any]] = None,
        prev_upstream: Optional[Any] = None,
        prev_cfg: Optional[BridgeRuntimeConfig] = None,
        prev_mounted: bool = False,
    ) -> None:
        try:
            await self._teardown_previous(prev_task, prev_recover, prev_upstream, prev_cfg, prev_mounted)
            if self._stopped:
                return
            upstream = upstream_factory()
            if isinstance(upstream, StdioMcpUpstream):
                upstream._on_tools_list_changed = self._handle_upstream_tools_changed
                upstream._on_exit = self._handle_upstream_exit
            self._upstream = upstream
            raw_tools = await upstream.connect()
            if self._stopped:
                await upstream.close()
                return
            await self._mount_tools(cfg, upstream, raw_tools)
        except asyncio.CancelledError:
            return
        except Exception as exc:
            if not self._stopped:
                await self._unmount_and_degrade(cfg, str(exc))

    async def _handle_upstream_tools_changed(self) -> None:
        if self._stopped or self._cfg is None or self._upstream is None:
            return
        async with self._lock:
            if self._stopped or self._cfg is None or self._upstream is None or not self._upstream.is_connected:
                return
            try:
                raw_tools = await self._upstream.refresh_tools()
                if self._stopped or self._cfg is None or self._upstream is None:
                    return
                await self._mount_tools(self._cfg, self._upstream, raw_tools)
            except Exception as exc:
                sys.stderr.write(f"[mcp-bridge] warning: failed refreshing tools after list_changed: {exc}\n")
                sys.stderr.flush()

    async def _handle_upstream_exit(self, reason: str) -> None:
        if self._stopped or self._cfg is None or self._upstream is None:
            return
        if self._recover_task is not None and not self._recover_task.done():
            return
        self._recover_task = asyncio.create_task(self._debounced_recover(reason))

    async def _debounced_recover(self, initial_reason: str) -> None:
        """Attempt quick transparent recovery BEFORE unmounting to avoid `<connectors-updated>` churn."""
        cfg = self._cfg
        upstream = self._upstream
        if cfg is None or upstream is None:
            return
        last_err = initial_reason
        for delay in self._retry_delays:
            if self._stopped:
                return
            await asyncio.sleep(delay)
            if self._stopped:
                return
            try:
                raw_tools = await upstream.connect()
                if self._stopped:
                    return
                await self._mount_tools(cfg, upstream, raw_tools)
                return
            except asyncio.CancelledError:
                return
            except Exception as exc:
                last_err = str(exc)
        if not self._stopped:
            await self._unmount_and_degrade(cfg, last_err)

    async def close(self) -> None:
        self._stopped = True
        for t in (self._task, self._recover_task):
            if t is not None and not t.done():
                t.cancel()
        for t in (self._task, self._recover_task):
            if t is not None:
                with contextlib.suppress(BaseException):
                    await t
        self._task = None
        self._recover_task = None
        if self._mounted and self._cfg is not None:
            self._conn.unmount_dynamic_mcp_route(self._cfg.route_path)
            self._mounted = False
        self._mounted_tools_signature = None
        up = self._upstream
        self._upstream = None
        if up is not None:
            with contextlib.suppress(Exception):
                await up.close()
