"""Outbound media upload, OGG/MP4 duration parsing, controlled sandbox downloads, and Python-side
six-layer anti-exfiltration defense in depth for Feishu connector."""

from __future__ import annotations

import asyncio
import contextlib
import mimetypes
import os
import re
import struct
import time
import uuid
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

from client import FeishuClient, fetch_pinned_remote_bytes, validate_feishu_id
from token_store import resolve_data_dir

MAX_IMAGE_BYTES = 10 * 1024 * 1024
MAX_FILE_BYTES = 30 * 1024 * 1024
SANDBOX_MAX_SINGLE_BYTES = 30 * 1024 * 1024
SANDBOX_MAX_TOTAL_BYTES = 200 * 1024 * 1024
SANDBOX_MAX_FILES = 200
SANDBOX_TTL_SEC = 24 * 3600.0

_SAFE_EXT_RE = re.compile(r"\A\.[a-z0-9]{1,10}\Z")
_FORBIDDEN_DOWNLOAD_EXTS = frozenset(
    {
        ".sh",
        ".bash",
        ".zsh",
        ".bat",
        ".cmd",
        ".ps1",
        ".psm1",
        ".exe",
        ".dll",
        ".com",
        ".msi",
        ".vbs",
        ".vbe",
        ".js",
        ".jse",
        ".wsf",
        ".wsh",
        ".scr",
        ".pif",
        ".hta",
        ".lnk",
        ".jar",
        ".app",
        ".command",
    }
)

_IMAGE_EXTS = frozenset({".jpg", ".jpeg", ".png", ".gif", ".bmp", ".webp", ".ico", ".tif", ".tiff", ".heic"})
_AUDIO_EXTS = frozenset({".opus", ".ogg", ".mp3", ".wav", ".m4a", ".aac"})
_VIDEO_EXTS = frozenset({".mp4", ".mov", ".webm", ".mkv", ".avi"})

_SENSITIVE_DIR_MARKERS = (
    "/.ssh",
    "/.aws",
    "/.gnupg",
    "/.kube",
    "/.docker",
    "/microsoft/credentials",
    "/microsoft/vault",
    "/system32/config",
    "/connector-secrets",
    "/bot-mcp-tickets",
    "/bot-memory-history",
)
_SENSITIVE_SYS_ROOTS = ("/etc", "/proc", "/sys", "/dev")
_EXEMPT_ENV_NAMES = frozenset({".env.example", ".env.sample", ".env.template", "env.example"})
_SENSITIVE_EXACT_NAMES = frozenset(
    {
        ".npmrc",
        ".netrc",
        ".git-credentials",
        "master.key",
        "soul.md",
        "memory.md",
        "settings.json",
        "relay.json",
        "connector-gateway.json",
    }
)
_SENSITIVE_EXTS = (
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".db",
    ".db-wal",
    ".db-shm",
    ".sqlite",
    ".sqlite3",
    ".dpapi",
)


def _is_symlink_or_reparse(path: Path) -> bool:
    try:
        st = os.lstat(path)
    except OSError:
        return False
    if os.path.islink(path):
        return True
    attrs = getattr(st, "st_file_attributes", 0)
    return bool(attrs & 0x0400)


def _norm_key(p: Path) -> str:
    s = str(p).replace("\\", "/")
    if s.startswith("//?/"):
        rest = s[4:]
        if len(rest) >= 2 and rest[1] == ":":
            s = rest
    return s.rstrip("/").lower()


def _starts_with_norm(target: Path, root: Path) -> bool:
    t = _norm_key(target)
    r = _norm_key(root)
    if not r:
        return False
    return t == r or t.startswith(r + "/")


def _is_sensitive_dir(path: Path) -> bool:
    norm = _norm_key(path)
    for root in _SENSITIVE_SYS_ROOTS:
        if norm == root or norm.startswith(root + "/"):
            return True
    for marker in _SENSITIVE_DIR_MARKERS:
        if norm.endswith(marker) or (marker + "/") in norm:
            return True
    return False


def _is_sensitive_filename(name: str) -> bool:
    clean = name.rstrip(". \t").lower()
    if not clean:
        return True
    if clean in _EXEMPT_ENV_NAMES:
        return False
    if clean == ".env" or clean.startswith(".env."):
        return True
    if clean in _SENSITIVE_EXACT_NAMES:
        return True
    if clean.startswith(("id_rsa", "id_ed25519", "id_ecdsa", "id_dsa")):
        return True
    if "secret" in clean or "credential" in clean:
        return True
    return any(clean.endswith(ext) for ext in _SENSITIVE_EXTS)


def _validate_raw_path_syntax(raw: str) -> str:
    trimmed = (raw or "").strip()
    if not trimmed:
        raise ValueError("Local file path is empty")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in trimmed):
        raise ValueError("File path contains forbidden control characters")
    if trimmed.startswith("\\\\") or trimmed.startswith("//"):
        raise ValueError("UNC and Windows device paths are forbidden")
    for seg in re.split(r"[\\/]", trimmed):
        if seg == "..":
            raise ValueError("Parent directory traversal ('..') is forbidden")
    after_drive = trimmed[2:] if (len(trimmed) >= 2 and trimmed[0].isalpha() and trimmed[1] == ":") else trimmed
    if ":" in after_drive:
        raise ValueError("NTFS Alternate Data Streams (':') are forbidden")
    return trimmed


def _is_forbidden_root_dir(root: Path) -> bool:
    p = Path(os.path.realpath(str(root)))
    key = _norm_key(p)
    if not key or key == "/" or (len(key) == 2 and key[1] == ":"):
        return True
    try:
        home_key = _norm_key(Path(os.path.realpath(str(Path.home()))))
        if home_key and key == home_key:
            return True
    except Exception:
        pass
    data_key = _norm_key(Path(os.path.realpath(str(resolve_data_dir()))))
    if data_key and key == data_key:
        return True
    return _is_sensitive_dir(p)


def collect_allowed_roots(conn: Any) -> List[Path]:
    """Collect allowlisted local media roots injected by yi-agentd (`_allowedMediaRoots`) and config."""
    roots: List[Path] = []
    seen = set()

    def _add(raw_path: str) -> None:
        t = (raw_path or "").strip()
        if not t:
            return
        try:
            _validate_raw_path_syntax(t)
        except ValueError:
            return
        p = Path(os.path.realpath(t))
        k = _norm_key(p)
        if k and k not in seen and not _is_forbidden_root_dir(p):
            seen.add(k)
            roots.append(p)

    for b in getattr(conn, "bindings", []) or []:
        meta = b.get("meta") if isinstance(b, dict) else None
        if isinstance(meta, dict):
            injected = meta.get("_allowedMediaRoots")
            if isinstance(injected, list):
                for item in injected:
                    if isinstance(item, str):
                        _add(item)

    cfg = getattr(conn, "config", {}) if hasattr(conn, "config") else {}
    raw_cfg_roots = cfg.get("allowedMediaRoots") if isinstance(cfg, dict) else None
    if isinstance(raw_cfg_roots, str):
        for part in re.split(r"[,\r\n]+", raw_cfg_roots):
            _add(part)
    elif isinstance(raw_cfg_roots, list):
        for part in raw_cfg_roots:
            if isinstance(part, str):
                _add(part)

    # Always include this connector's own sandbox downloads directory so fetched Feishu media can be forwarded.
    cid = (getattr(conn, "connector_id", "") or os.environ.get("YCP_CONNECTOR_ID", "")).strip()
    if cid:
        _add(str(sandbox_download_dir(cid)))
    return roots


def _strip_norm_verbatim(s: str) -> str:
    norm = s.replace("\\", "/")
    if norm.startswith("//?/"):
        rest = norm[4:]
        if len(rest) >= 2 and rest[1] == ":":
            return rest
    return norm


def _is_safe_data_dir_rel_path(rel_data: str, connector_id: str) -> bool:
    """Strictly allow only `<data_dir>/connector-downloads/<current_cid>/...`,
    `<data_dir>/bots/<bot_id>/outbox/...`, and `<data_dir>/bots/<bot_id>/tasks/<task_id>/...`."""
    segs = [s for s in rel_data.split("/") if s]
    if not segs:
        return False
    cid = (connector_id or os.environ.get("YCP_CONNECTOR_ID") or "").strip().lower()
    if segs[0] == "connector-downloads":
        return bool(cid) and len(segs) >= 3 and segs[1] == cid
    if segs[0] == "bots" and len(segs) >= 4 and segs[1]:
        if segs[2] == "outbox":
            return True
        if segs[2] == "tasks" and len(segs) >= 5 and segs[3]:
            return True
    return False


def validate_local_media_path(
    raw_path: str,
    allowed_roots: Sequence[Path],
    *,
    connector_id: str = "",
    max_bytes: int = MAX_FILE_BYTES,
) -> Path:
    """Python-side Layer 1/2/4 defense-in-depth validation matching Rust `media_guard.rs`."""
    trimmed = _validate_raw_path_syntax(raw_path)
    if not allowed_roots:
        raise PermissionError("No allowlisted local media roots are configured")
    raw = Path(trimmed)
    if not raw.is_absolute():
        raise PermissionError("Local file path must be an absolute path inside an allowlisted directory")
    if _is_symlink_or_reparse(raw):
        raise PermissionError(f"Refusing symlink or reparse point: {raw}")

    real_target = Path(os.path.realpath(str(raw)))
    target_norm = _strip_norm_verbatim(str(real_target))
    target_key = _norm_key(real_target)
    matched_root: Optional[Path] = None
    for root in allowed_roots:
        real_root = Path(os.path.realpath(str(root)))
        if _is_forbidden_root_dir(real_root):
            continue
        root_key = _norm_key(real_root)
        if _starts_with_norm(real_target, real_root) and target_key != root_key:
            # Walk components under root using case-normalized prefix slicing (safe on Windows)
            root_norm = _strip_norm_verbatim(str(real_root)).rstrip("/")
            rel_tail = target_norm[len(root_norm) :].lstrip("/")
            if os.path.normcase(target_norm[: len(root_norm)]) != os.path.normcase(root_norm):
                continue
            cur = real_root
            for part in [seg for seg in rel_tail.split("/") if seg]:
                cur = cur / part
                if _is_symlink_or_reparse(cur):
                    raise PermissionError(f"Refusing symlink or reparse point along path: {cur}")
            matched_root = real_root
            break
    if matched_root is None:
        raise PermissionError(f"File '{raw}' is outside all allowlisted directories")

    data_dir = Path(os.path.realpath(str(resolve_data_dir())))
    if _starts_with_norm(real_target, data_dir):
        rel_data = target_key[len(_norm_key(data_dir)) :].lstrip("/")
        if not _is_safe_data_dir_rel_path(rel_data, connector_id):
            raise PermissionError("Access denied: files inside Yi Console data directory are blocked by default")

    if _is_sensitive_dir(real_target):
        raise PermissionError("Access denied: file is inside a protected sensitive directory")
    if _is_sensitive_filename(real_target.name):
        raise PermissionError(f"Access denied: '{real_target.name}' matches sensitive file denylist")

    st = os.lstat(real_target)
    if not os.path.isfile(real_target) or _is_symlink_or_reparse(real_target):
        raise PermissionError("Target must be a regular non-symlink file")
    if st.st_size > max_bytes:
        raise ValueError(f"File '{real_target.name}' ({st.st_size} bytes) exceeds limit ({max_bytes} bytes)")
    return real_target


# ---------- Controlled Sandbox Downloads (B2 fix: ZERO arbitrary output_path) ----------


def sandbox_download_dir(connector_id: str) -> Path:
    cid = (connector_id or os.environ.get("YCP_CONNECTOR_ID") or "feishu-bot").strip()
    if not cid or "/" in cid or "\\" in cid or ".." in cid or ":" in cid:
        raise ValueError(f"Invalid connector_id for sandbox downloads: {connector_id!r}")
    return resolve_data_dir() / "connector-downloads" / cid


def _ensure_safe_sandbox_dir(connector_id: str) -> Path:
    base = resolve_data_dir()
    base.mkdir(parents=True, exist_ok=True)
    cur = base
    for seg in ("connector-downloads", (connector_id or os.environ.get("YCP_CONNECTOR_ID") or "feishu-bot").strip()):
        cur = cur / seg
        if cur.exists():
            if _is_symlink_or_reparse(cur) or not cur.is_dir():
                raise PermissionError(f"Refusing symlink or non-directory download path: {cur}")
        else:
            cur.mkdir(mode=0o700, exist_ok=True)
        if os.name != "nt":
            with contextlib.suppress(OSError):
                os.chmod(cur, 0o700)
    return cur


def sanitize_download_extension(suggested_name: Optional[str] = None, mime_type: Optional[str] = None) -> str:
    ext = ""
    if suggested_name:
        ext = Path(suggested_name).suffix.lower().strip()
    if not ext and mime_type:
        guessed = mimetypes.guess_extension(mime_type.split(";", 1)[0].strip().lower())
        if guessed:
            ext = guessed.lower()
    if not ext or not _SAFE_EXT_RE.fullmatch(ext) or ext in _FORBIDDEN_DOWNLOAD_EXTS:
        return ".bin"
    return ext


def _prune_sandbox_dir(directory: Path, *, incoming_bytes: int = 0) -> None:
    now = time.time()
    entries: List[Tuple[float, int, Path]] = []
    total_bytes = 0
    for child in list(directory.iterdir()):
        if _is_symlink_or_reparse(child) or not child.is_file():
            continue
        try:
            st = child.stat()
        except OSError:
            continue
        if (now - st.st_mtime) > SANDBOX_TTL_SEC:
            with contextlib.suppress(OSError):
                child.unlink()
            continue
        entries.append((st.st_mtime, st.st_size, child))
        total_bytes += st.st_size

    entries.sort(key=lambda x: x[0])  # oldest first (LRU by mtime)
    while entries and (
        len(entries) >= SANDBOX_MAX_FILES or (total_bytes + incoming_bytes) > SANDBOX_MAX_TOTAL_BYTES
    ):
        _mtime, sz, victim = entries.pop(0)
        with contextlib.suppress(OSError):
            victim.unlink()
            total_bytes -= sz


def save_sandbox_download(
    connector_id: str,
    data: bytes,
    *,
    suggested_name: Optional[str] = None,
    mime_type: Optional[str] = None,
) -> Dict[str, Any]:
    """Atomically persist downloaded bytes into `<YCP_DATA_DIR>/connector-downloads/<connector_id>/{uuid}{safe_ext}`."""
    if len(data) > SANDBOX_MAX_SINGLE_BYTES:
        raise ValueError(f"Downloaded payload ({len(data)} bytes) exceeds 30 MiB sandbox limit")
    directory = _ensure_safe_sandbox_dir(connector_id)
    _prune_sandbox_dir(directory, incoming_bytes=len(data))
    safe_ext = sanitize_download_extension(suggested_name, mime_type)
    file_name = f"{uuid.uuid4().hex}{safe_ext}"
    target = directory / file_name

    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    if hasattr(os, "O_BINARY"):
        flags |= os.O_BINARY
    fd = os.open(str(target), flags, 0o600)
    try:
        view = memoryview(data)
        written = 0
        while written < len(data):
            n = os.write(fd, view[written:])
            if n <= 0:
                raise OSError("Short write to sandbox download file")
            written += n
        os.fsync(fd)
    except BaseException:
        os.close(fd)
        with contextlib.suppress(OSError):
            os.unlink(target)
        raise
    os.close(fd)
    if os.name != "nt":
        with contextlib.suppress(OSError):
            os.chmod(target, 0o600)
    return {
        "savedPath": str(target),
        "fileName": file_name,
        "mimeType": mime_type or "application/octet-stream",
        "sizeBytes": len(data),
    }


# ---------- Pure-Python OGG/Opus & MP4 Duration Parsers ----------


def parse_ogg_opus_duration(data: bytes) -> Optional[int]:
    """Extract duration in milliseconds from an OGG/Opus stream using granule position & pre-skip."""
    if len(data) < 28 or not data.startswith(b"OggS"):
        return None
    pre_skip = 0
    opus_head_idx = data.find(b"OpusHead")
    if opus_head_idx >= 0 and opus_head_idx + 12 <= len(data):
        pre_skip = struct.unpack_from("<H", data, opus_head_idx + 10)[0]
    last_granule = 0
    pos = 0
    n = len(data)
    while pos + 27 <= n:
        idx = data.find(b"OggS", pos)
        if idx < 0 or idx + 27 > n:
            break
        granule = struct.unpack_from("<q", data, idx + 6)[0]
        if granule > last_granule:
            last_granule = granule
        seg_count = data[idx + 26]
        hdr_end = idx + 27 + seg_count
        if hdr_end > n:
            break
        body_len = sum(data[idx + 27 : hdr_end])
        pos = hdr_end + body_len
    if last_granule <= pre_skip:
        return None
    # Opus always uses a 48 kHz granule clock per RFC 7845.
    return max(1, int(((last_granule - pre_skip) * 1000) / 48000))


def parse_mp4_duration(data: bytes) -> Optional[int]:
    """Extract duration in milliseconds from MP4/MOV `moov` -> `mvhd` atom."""
    n = len(data)

    def _walk(start: int, end: int) -> Optional[int]:
        pos = start
        while pos + 8 <= end:
            size, box_type = struct.unpack_from(">I4s", data, pos)
            hdr = 8
            if size == 1:
                if pos + 16 > end:
                    break
                size = struct.unpack_from(">Q", data, pos + 8)[0]
                hdr = 16
            elif size == 0:
                size = end - pos
            if size < hdr or pos + size > end:
                break
            body_start = pos + hdr
            body_end = pos + size
            if box_type == b"moov":
                found = _walk(body_start, body_end)
                if found is not None:
                    return found
            elif box_type == b"mvhd":
                if body_start + 20 <= body_end:
                    version = data[body_start]
                    if version == 0 and body_start + 20 <= body_end:
                        timescale, duration = struct.unpack_from(">II", data, body_start + 12)
                        if timescale > 0 and duration > 0:
                            return max(1, int((duration * 1000) / timescale))
                    elif version == 1 and body_start + 32 <= body_end:
                        timescale, duration = struct.unpack_from(">IQ", data, body_start + 20)
                        if timescale > 0 and duration > 0:
                            return max(1, int((duration * 1000) / timescale))
            pos = body_end
        return None

    return _walk(0, n)


# ---------- Outbound Media Upload & Send ----------


def detect_media_kind(file_name: str, media_type_hint: Optional[str] = None) -> str:
    hint = (media_type_hint or "").strip().lower()
    if hint in ("image", "audio", "video", "file"):
        return hint
    ext = Path(file_name).suffix.lower()
    if ext in _IMAGE_EXTS:
        return "image"
    if ext in _AUDIO_EXTS:
        return "audio"
    if ext in _VIDEO_EXTS:
        return "video"
    return "file"


def map_feishu_file_type(file_name: str, kind: str) -> str:
    ext = Path(file_name).suffix.lower()
    if kind == "audio" or ext in (".opus", ".ogg"):
        return "opus"
    if kind == "video" or ext in (".mp4", ".mov"):
        return "mp4"
    if ext == ".pdf":
        return "pdf"
    if ext in (".doc", ".docx"):
        return "doc"
    if ext in (".xls", ".xlsx"):
        return "xls"
    if ext in (".ppt", ".pptx"):
        return "ppt"
    return "stream"


async def load_outbound_media_bytes(
    conn: Any,
    *,
    file_path: Optional[str] = None,
    url: Optional[str] = None,
    file_name: Optional[str] = None,
    media_type: Optional[str] = None,
    max_bytes: int = MAX_FILE_BYTES,
) -> Tuple[bytes, str, str, str]:
    """Return `(raw_bytes, resolved_name, media_kind, mime_type)` with full Layer 1-4 checks."""
    if file_path and url:
        raise ValueError("Provide either `file_path` or `url`, not both")
    if not file_path and not url:
        raise ValueError("Either `file_path` or `url` is required")

    cfg_max = MAX_FILE_BYTES
    if hasattr(conn, "config") and isinstance(conn.config, dict):
        try:
            cfg_max = min(MAX_FILE_BYTES, max(1024, int(conn.config.get("maxMediaBytes") or MAX_FILE_BYTES)))
        except (TypeError, ValueError):
            cfg_max = MAX_FILE_BYTES
    eff_max = min(max_bytes, cfg_max)

    if file_path:
        roots = collect_allowed_roots(conn)
        cid = (getattr(conn, "connector_id", "") or os.environ.get("YCP_CONNECTOR_ID", "")).strip()
        safe_path = validate_local_media_path(file_path, roots, connector_id=cid, max_bytes=eff_max)
        name = (file_name or "").strip() or safe_path.name
        kind = detect_media_kind(name, media_type)
        limit = min(eff_max, MAX_IMAGE_BYTES) if kind == "image" else eff_max
        raw = await asyncio.to_thread(safe_path.read_bytes)
        if len(raw) > limit:
            raise ValueError(f"File '{name}' ({len(raw)} bytes) exceeds {limit} byte limit for {kind}")
        mime = mimetypes.guess_type(name)[0] or "application/octet-stream"
        return raw, name, kind, mime

    # Remote URL via DNS-pinned Layer 3 SSRF guard (executed off the asyncio event loop)
    assert url is not None
    raw, mime = await asyncio.to_thread(fetch_pinned_remote_bytes, url, max_bytes=eff_max)
    name = (file_name or "").strip()
    if not name:
        url_path = Path(url.split("?", 1)[0]).name
        name = url_path if url_path else f"attachment{sanitize_download_extension(None, mime)}"
    kind = detect_media_kind(name, media_type)
    if kind == "image" and len(raw) > MAX_IMAGE_BYTES:
        raise ValueError(f"Image '{name}' ({len(raw)} bytes) exceeds 10 MiB limit")
    return raw, name, kind, mime


async def upload_and_send_media(
    feishu: FeishuClient,
    conn: Any,
    *,
    receive_id: Optional[str] = None,
    receive_id_type: Optional[str] = None,
    reply_to_message_id: Optional[str] = None,
    reply_in_thread: bool = False,
    file_path: Optional[str] = None,
    url: Optional[str] = None,
    file_name: Optional[str] = None,
    media_type: Optional[str] = None,
) -> Dict[str, Any]:
    raw, name, kind, mime = await load_outbound_media_bytes(
        conn,
        file_path=file_path,
        url=url,
        file_name=file_name,
        media_type=media_type,
    )
    if kind == "image":
        up = await feishu.upload_multipart(
            "/open-apis/im/v1/images",
            {"image_type": "message"},
            "image",
            name,
            raw,
            content_type=mime,
        )
        image_key = str((up.get("data") or {}).get("image_key") or "")
        if not image_key:
            raise RuntimeError("Feishu image upload returned no image_key")
        msg_type = "image"
        content: Dict[str, Any] = {"image_key": image_key}
        media_key = image_key
    else:
        ftype = map_feishu_file_type(name, kind)
        fields: Dict[str, str] = {"file_type": ftype, "file_name": name}
        dur: Optional[int] = None
        if kind == "audio":
            dur = parse_ogg_opus_duration(raw)
        elif kind == "video":
            dur = parse_mp4_duration(raw)
        if dur is not None:
            fields["duration"] = str(dur)
        up = await feishu.upload_multipart(
            "/open-apis/im/v1/files",
            fields,
            "file",
            name,
            raw,
            content_type=mime,
        )
        file_key = str((up.get("data") or {}).get("file_key") or "")
        if not file_key:
            raise RuntimeError("Feishu file upload returned no file_key")
        if kind == "audio":
            msg_type = "audio"
            content = {"file_key": file_key}
        elif kind == "video":
            msg_type = "media"
            content = {"file_key": file_key, "file_name": name}
        else:
            msg_type = "file"
            content = {"file_key": file_key}
        media_key = file_key

    if reply_to_message_id:
        mid = await feishu.reply_message(
            validate_feishu_id(reply_to_message_id, "replyToMessageId"),
            msg_type,
            content,
            reply_in_thread=reply_in_thread,
        )
    else:
        if not receive_id:
            raise ValueError("Either receive_id or reply_to_message_id is required")
        rid = validate_feishu_id(receive_id, "receiveId")
        rtype = receive_id_type or ("open_id" if rid.startswith("ou_") else "chat_id")
        mid = await feishu.send_message(rtype, rid, msg_type, content)

    return {
        "sent": True,
        "messageId": mid,
        "mediaType": kind,
        "msgType": msg_type,
        "mediaKey": media_key,
        "fileName": name,
        "sizeBytes": len(raw),
    }
