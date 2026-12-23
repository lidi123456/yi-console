"""Cross-platform zero-dependency encrypted UAT token store for Feishu connector.

Storage key isolation: `{connector_id}:{app_id}:{user_open_id}`
Directory base priority: `YCP_DATA_DIR` -> `YI_CONSOLE_HOME` -> `~/.yi-console`.

Platform backends:
- Windows: Python stdlib `ctypes.WinDLL("crypt32", use_last_error=True)` + `kernel32` calling
  `CryptProtectData` / `CryptUnprotectData` (`CRYPTPROTECT_UI_FORBIDDEN = 0x01`, full Win64
  `DATA_BLOB` / `argtypes` / `restype` declarations, `LocalFree` in `finally`, cross-process
  lockfile + atomic `os.replace` retry on `PermissionError`).
- macOS: System Keychain via `security -i` reading commands strictly from `stdin` (zero secrets in
  argv), 5s timeout, hex-output decoding, automatic fallback to `0700`/`0600` isolated file if
  Keychain is locked/unavailable.
- Linux / fallback: `<base_dir>/connector-secrets/feishu-uat/<connector_id>/<sha256>.json` with
  `0700` dir, `fcntl.flock` lock, `O_CREAT|O_EXCL|O_NOFOLLOW` `0600` temp file + `fsync` + `os.replace`.
"""

from __future__ import annotations

import contextlib
import ctypes
import hashlib
import json
import os
import secrets
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional

KEYCHAIN_SERVICE = "yi-console-feishu-uat"
CRYPTPROTECT_UI_FORBIDDEN = 0x01


def mask_token(token: Optional[str]) -> str:
    if not token:
        return "<empty>"
    s = str(token)
    if len(s) <= 4:
        return "****"
    return f"****{s[-4:]}"


def resolve_data_dir() -> Path:
    for env_key in ("YCP_DATA_DIR", "YI_CONSOLE_HOME"):
        val = os.environ.get(env_key, "").strip()
        if val:
            return Path(val)
    return Path.home() / ".yi-console"


def _sanitize_connector_id(connector_id: str) -> str:
    clean = (connector_id or "default").strip()
    if not clean or "/" in clean or "\\" in clean or ".." in clean or ":" in clean:
        raise ValueError(f"Invalid connector_id for token store: {connector_id!r}")
    return clean


def _secret_dir(connector_id: str) -> Path:
    cid = _sanitize_connector_id(connector_id)
    return resolve_data_dir() / "connector-secrets" / "feishu-uat" / cid


def _storage_key(connector_id: str, app_id: str, user_open_id: str) -> str:
    return f"{connector_id}:{app_id}:{user_open_id}"


def _key_hash(key: str) -> str:
    return hashlib.sha256(key.encode("utf-8")).hexdigest()


def _is_symlink_or_reparse(path: Path) -> bool:
    try:
        st = os.lstat(path)
    except OSError:
        return False
    if os.path.islink(path):
        return True
    attrs = getattr(st, "st_file_attributes", 0)
    if attrs & 0x0400:  # FILE_ATTRIBUTE_REPARSE_POINT on Windows
        return True
    return False


def _ensure_safe_secret_dir(connector_id: str) -> Path:
    base = resolve_data_dir()
    base.mkdir(parents=True, exist_ok=True)
    cur = base
    for seg in ("connector-secrets", "feishu-uat", _sanitize_connector_id(connector_id)):
        cur = cur / seg
        if cur.exists():
            if _is_symlink_or_reparse(cur) or not cur.is_dir():
                raise PermissionError(f"Refusing symlink or non-directory secret path: {cur}")
        else:
            cur.mkdir(mode=0o700, exist_ok=True)
        if os.name != "nt":
            with contextlib.suppress(OSError):
                os.chmod(cur, 0o700)
    return cur


@contextlib.contextmanager
def _cross_process_lock(directory: Path) -> Iterator[None]:
    lock_path = directory / ".store.lock"
    if os.name == "nt":
        import msvcrt

        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR)
        locked = False
        try:
            for attempt in range(25):
                try:
                    msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                    locked = True
                    break
                except OSError:
                    time.sleep(0.02 * min(attempt + 1, 5))
            if not locked:
                msvcrt.locking(fd, msvcrt.LK_LOCK, 1)
                locked = True
            yield
        finally:
            if locked:
                with contextlib.suppress(OSError):
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
            with contextlib.suppress(OSError):
                os.close(fd)
    else:
        import fcntl

        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            yield
        finally:
            with contextlib.suppress(OSError):
                fcntl.flock(fd, fcntl.LOCK_UN)
            with contextlib.suppress(OSError):
                os.close(fd)


def _atomic_write_bytes(target: Path, data: bytes) -> None:
    if target.exists() and _is_symlink_or_reparse(target):
        raise PermissionError(f"Refusing to overwrite symlink: {target}")
    tmp = target.parent / f".{target.name}.{secrets.token_hex(6)}.tmp"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    if hasattr(os, "O_BINARY"):
        flags |= os.O_BINARY
    fd = os.open(str(tmp), flags, 0o600)
    try:
        try:
            view = memoryview(data)
            written = 0
            while written < len(data):
                n = os.write(fd, view[written:])
                if n <= 0:
                    raise OSError("Short write to token temp file")
                written += n
            os.fsync(fd)
        finally:
            os.close(fd)
        if os.name != "nt":
            with contextlib.suppress(OSError):
                os.chmod(tmp, 0o600)
        last_err: Optional[OSError] = None
        for attempt in range(5):
            try:
                os.replace(tmp, target)
                return
            except PermissionError as exc:
                last_err = exc
                time.sleep(0.03 * (2 ** attempt))
        if last_err is not None:
            raise last_err
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise


# ---------- Windows Win64-safe DPAPI via ctypes.WinDLL ----------


def _dpapi_protect(plaintext: bytes) -> bytes:
    if sys.platform != "win32":
        raise RuntimeError("DPAPI is only available on Windows")
    from ctypes import wintypes

    class DATA_BLOB(ctypes.Structure):
        _fields_ = [
            ("cbData", wintypes.DWORD),
            ("pbData", ctypes.POINTER(ctypes.c_byte)),
        ]

    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    crypt32.CryptProtectData.argtypes = [
        ctypes.POINTER(DATA_BLOB),
        wintypes.LPCWSTR,
        ctypes.POINTER(DATA_BLOB),
        ctypes.c_void_p,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(DATA_BLOB),
    ]
    crypt32.CryptProtectData.restype = wintypes.BOOL

    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.restype = ctypes.c_void_p

    buf = (ctypes.c_byte * len(plaintext)).from_buffer_copy(plaintext) if plaintext else None
    in_blob = DATA_BLOB(len(plaintext), buf)
    out_blob = DATA_BLOB()

    ok = crypt32.CryptProtectData(
        ctypes.byref(in_blob),
        "YiConsoleFeishuUAT",
        None,
        None,
        None,
        CRYPTPROTECT_UI_FORBIDDEN,
        ctypes.byref(out_blob),
    )
    if not ok:
        err = ctypes.get_last_error()
        raise OSError(f"CryptProtectData failed with Win32 error {err}")
    try:
        return ctypes.string_at(out_blob.pbData, out_blob.cbData)
    finally:
        if out_blob.pbData:
            kernel32.LocalFree(out_blob.pbData)


def _dpapi_unprotect(ciphertext: bytes) -> bytes:
    if sys.platform != "win32":
        raise RuntimeError("DPAPI is only available on Windows")
    from ctypes import wintypes

    class DATA_BLOB(ctypes.Structure):
        _fields_ = [
            ("cbData", wintypes.DWORD),
            ("pbData", ctypes.POINTER(ctypes.c_byte)),
        ]

    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

    crypt32.CryptUnprotectData.argtypes = [
        ctypes.POINTER(DATA_BLOB),
        ctypes.POINTER(wintypes.LPWSTR),
        ctypes.POINTER(DATA_BLOB),
        ctypes.c_void_p,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(DATA_BLOB),
    ]
    crypt32.CryptUnprotectData.restype = wintypes.BOOL

    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.restype = ctypes.c_void_p

    buf = (ctypes.c_byte * len(ciphertext)).from_buffer_copy(ciphertext) if ciphertext else None
    in_blob = DATA_BLOB(len(ciphertext), buf)
    out_blob = DATA_BLOB()
    desc_ptr = wintypes.LPWSTR()

    ok = crypt32.CryptUnprotectData(
        ctypes.byref(in_blob),
        ctypes.byref(desc_ptr),
        None,
        None,
        None,
        CRYPTPROTECT_UI_FORBIDDEN,
        ctypes.byref(out_blob),
    )
    if not ok:
        err = ctypes.get_last_error()
        raise OSError(f"CryptUnprotectData failed with Win32 error {err}")
    try:
        return ctypes.string_at(out_blob.pbData, out_blob.cbData)
    finally:
        if desc_ptr:
            kernel32.LocalFree(desc_ptr)
        if out_blob.pbData:
            kernel32.LocalFree(out_blob.pbData)


# ---------- macOS Keychain via `security -i` stdin (zero secrets in argv) ----------


def _escape_security_arg(val: str) -> str:
    escaped = val.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "").replace("\r", "")
    return f'"{escaped}"'


def _decode_keychain_password_output(raw: str) -> str:
    text = raw.strip()
    hex_candidate = text[2:] if text.lower().startswith("0x") else text
    if hex_candidate and len(hex_candidate) % 2 == 0 and all(c in "0123456789abcdefABCDEF" for c in hex_candidate):
        try:
            decoded = bytes.fromhex(hex_candidate).decode("utf-8")
            if decoded.startswith("{") and decoded.endswith("}"):
                return decoded
        except Exception:
            pass
    return text


def _macos_keychain_save(account: str, payload_json: str) -> bool:
    if sys.platform != "darwin" or os.environ.get("YI_FEISHU_DISABLE_KEYCHAIN") == "1":
        return False
    cmd_line = (
        f"add-generic-password -U -s {_escape_security_arg(KEYCHAIN_SERVICE)} "
        f"-a {_escape_security_arg(account)} -w {_escape_security_arg(payload_json)}\n"
    )
    try:
        proc = subprocess.run(
            ["security", "-i"],
            input=cmd_line,
            text=True,
            capture_output=True,
            timeout=5.0,
            check=False,
        )
        return proc.returncode == 0 and not (proc.stderr or "").strip()
    except Exception:
        return False


def _macos_keychain_load(account: str) -> Optional[str]:
    if sys.platform != "darwin" or os.environ.get("YI_FEISHU_DISABLE_KEYCHAIN") == "1":
        return None
    cmd_line = (
        f"find-generic-password -w -s {_escape_security_arg(KEYCHAIN_SERVICE)} "
        f"-a {_escape_security_arg(account)}\n"
    )
    try:
        proc = subprocess.run(
            ["security", "-i"],
            input=cmd_line,
            text=True,
            capture_output=True,
            timeout=5.0,
            check=False,
        )
        if proc.returncode != 0 or (proc.stderr or "").strip():
            return None
        out = _decode_keychain_password_output(proc.stdout)
        return out if out else None
    except Exception:
        return None


def _macos_keychain_delete(account: str) -> bool:
    if sys.platform != "darwin" or os.environ.get("YI_FEISHU_DISABLE_KEYCHAIN") == "1":
        return False
    cmd_line = (
        f"delete-generic-password -s {_escape_security_arg(KEYCHAIN_SERVICE)} "
        f"-a {_escape_security_arg(account)}\n"
    )
    try:
        proc = subprocess.run(
            ["security", "-i"],
            input=cmd_line,
            text=True,
            capture_output=True,
            timeout=5.0,
            check=False,
        )
        return proc.returncode == 0 and not (proc.stderr or "").strip()
    except Exception:
        return False


# ---------- Unified Token Store API ----------


class UatTokenStore:
    """Persistent, instance-isolated UAT store."""

    def _entry_path(self, connector_id: str, key: str) -> Path:
        ext = ".dpapi" if sys.platform == "win32" else ".json"
        return _secret_dir(connector_id) / f"{_key_hash(key)}{ext}"

    def _index_path(self, connector_id: str) -> Path:
        return _secret_dir(connector_id) / "index.json"

    def _read_index_unlocked(self, directory: Path) -> Dict[str, Dict[str, Any]]:
        idx = directory / "index.json"
        if not idx.is_file() or _is_symlink_or_reparse(idx):
            return {}
        try:
            data = json.loads(idx.read_text(encoding="utf-8"))
            return data if isinstance(data, dict) else {}
        except Exception:
            return {}

    def _write_index_unlocked(self, directory: Path, index: Dict[str, Dict[str, Any]]) -> None:
        raw = json.dumps(index, ensure_ascii=True, separators=(",", ":")).encode("utf-8")
        _atomic_write_bytes(directory / "index.json", raw)

    def save_token(
        self,
        connector_id: str,
        app_id: str,
        user_open_id: str,
        token_data: Dict[str, Any],
    ) -> None:
        directory = _ensure_safe_secret_dir(connector_id)
        key = _storage_key(connector_id, app_id, user_open_id)
        record = dict(token_data)
        record["connectorId"] = connector_id
        record["appId"] = app_id
        record["userOpenId"] = user_open_id
        record["updatedAt"] = int(time.time())
        payload_json = json.dumps(record, ensure_ascii=True, separators=(",", ":"))

        with _cross_process_lock(directory):
            backend = "file"
            if sys.platform == "win32":
                ciphertext = _dpapi_protect(payload_json.encode("utf-8"))
                _atomic_write_bytes(self._entry_path(connector_id, key), ciphertext)
                backend = "dpapi"
            elif sys.platform == "darwin" and _macos_keychain_save(key, payload_json):
                backend = "keychain"
                # Remove any stale fallback file
                fb = self._entry_path(connector_id, key)
                if fb.exists() and not _is_symlink_or_reparse(fb):
                    with contextlib.suppress(OSError):
                        fb.unlink()
            else:
                _atomic_write_bytes(self._entry_path(connector_id, key), payload_json.encode("utf-8"))
                backend = "file"

            # Store non-secret metadata index so we can list/revoke without scanning Keychain.
            idx = self._read_index_unlocked(directory)
            idx[key] = {
                "appId": app_id,
                "userOpenId": user_open_id,
                "userName": str(record.get("userName") or ""),
                "scope": str(record.get("scope") or ""),
                "expiresAt": int(record.get("expiresAt") or 0),
                "refreshExpiresAt": int(record.get("refreshExpiresAt") or 0),
                "backend": backend,
                "updatedAt": record["updatedAt"],
            }
            self._write_index_unlocked(directory, idx)

    def load_token(
        self,
        connector_id: str,
        app_id: str,
        user_open_id: str,
    ) -> Optional[Dict[str, Any]]:
        directory = _secret_dir(connector_id)
        if not directory.is_dir() or _is_symlink_or_reparse(directory):
            return None
        key = _storage_key(connector_id, app_id, user_open_id)
        with _cross_process_lock(directory):
            if sys.platform == "darwin":
                raw = _macos_keychain_load(key)
                if raw:
                    try:
                        parsed = json.loads(raw)
                        if isinstance(parsed, dict):
                            return parsed
                    except Exception:
                        pass
            path = self._entry_path(connector_id, key)
            if not path.is_file() or _is_symlink_or_reparse(path):
                return None
            try:
                raw_bytes = path.read_bytes()
                if sys.platform == "win32":
                    plain = _dpapi_unprotect(raw_bytes).decode("utf-8")
                else:
                    plain = raw_bytes.decode("utf-8")
                parsed = json.loads(plain)
                return parsed if isinstance(parsed, dict) else None
            except Exception:
                return None

    def delete_token(self, connector_id: str, app_id: str, user_open_id: str) -> bool:
        directory = _secret_dir(connector_id)
        key = _storage_key(connector_id, app_id, user_open_id)
        if not directory.is_dir() or _is_symlink_or_reparse(directory):
            if sys.platform == "darwin":
                return _macos_keychain_delete(key)
            return False
        removed = False
        with _cross_process_lock(directory):
            if sys.platform == "darwin" and _macos_keychain_delete(key):
                removed = True
            path = self._entry_path(connector_id, key)
            if path.exists() and not _is_symlink_or_reparse(path):
                with contextlib.suppress(OSError):
                    path.unlink()
                    removed = True
            idx = self._read_index_unlocked(directory)
            if key in idx:
                idx.pop(key, None)
                self._write_index_unlocked(directory, idx)
                removed = True
        return removed

    def list_tokens_meta(self, connector_id: str, app_id: Optional[str] = None) -> List[Dict[str, Any]]:
        """Return sanitized metadata records (NEVER containing access_token or refresh_token)."""
        directory = _secret_dir(connector_id)
        if not directory.is_dir() or _is_symlink_or_reparse(directory):
            return []
        with _cross_process_lock(directory):
            idx = self._read_index_unlocked(directory)
            out: List[Dict[str, Any]] = []
            for entry in idx.values():
                if not isinstance(entry, dict):
                    continue
                if app_id and entry.get("appId") != app_id:
                    continue
                out.append(dict(entry))
            return out

    def delete_all_for_connector(self, connector_id: str, *, app_id: Optional[str] = None, user_open_id: Optional[str] = None) -> int:
        directory = _secret_dir(connector_id)
        if not directory.is_dir() or _is_symlink_or_reparse(directory):
            return 0
        count = 0
        with _cross_process_lock(directory):
            idx = self._read_index_unlocked(directory)
            to_remove = []
            for key, meta in list(idx.items()):
                if app_id and meta.get("appId") != app_id:
                    continue
                if user_open_id and meta.get("userOpenId") != user_open_id:
                    continue
                to_remove.append(key)
            for key in to_remove:
                if sys.platform == "darwin":
                    _macos_keychain_delete(key)
                p = self._entry_path(connector_id, key)
                if p.exists() and not _is_symlink_or_reparse(p):
                    with contextlib.suppress(OSError):
                        p.unlink()
                idx.pop(key, None)
                count += 1
            if app_id is None and user_open_id is None:
                # Also remove any orphaned secret files
                for child in list(directory.iterdir()):
                    if child.name == ".store.lock" or _is_symlink_or_reparse(child):
                        continue
                    with contextlib.suppress(OSError):
                        if child.is_file():
                            child.unlink()
                self._write_index_unlocked(directory, {})
            else:
                self._write_index_unlocked(directory, idx)
        return count

    def purge_connector_dir(self, connector_id: str) -> None:
        self.delete_all_for_connector(connector_id)
        directory = _secret_dir(connector_id)
        if directory.is_dir() and not _is_symlink_or_reparse(directory):
            with contextlib.suppress(OSError):
                shutil.rmtree(directory)
