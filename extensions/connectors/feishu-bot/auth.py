"""Feishu UAT (User Access Token) RFC 8628 Device Flow, refresh locking, App/User Scope guidance cards,
non-blocking auto-auth, and desktop `--auth` / `--revoke-uat` CLI drivers.

100% pure English built-in card copy and logs. Zero third-party dependencies.
"""

from __future__ import annotations

import asyncio
import base64
import json
import os
import sys
import time
import urllib.error
import urllib.parse
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Set, Tuple

from yi_connector import AuthChannel

from client import (
    APP_SCOPE_MISSING_CODE,
    USER_SCOPE_MISSING_CODE,
    FeishuApiError,
    FeishuClient,
    FeishuHttpError,
    derive_accounts_base,
    redact_urls_in_text,
)
from scopes import (
    AppScopeChecker,
    SENSITIVE_SCOPES,
    all_unique_user_scopes,
    build_app_permission_url,
    filter_non_sensitive_scopes,
)
from token_store import UatTokenStore, mask_token

FATAL_REFRESH_CODES = frozenset({20026, 20037, 20064, 20073})
FATAL_REFRESH_ERRORS = frozenset({"invalid_grant", "invalid_token", "expired_token"})
TRANSIENT_REFRESH_CODES = frozenset({20050})
REFRESH_EARLY_SEC = 300
AUTO_AUTH_COOLDOWN_SEC = 30.0


class UatTransientRefreshError(RuntimeError):
    """Raised when a Feishu UAT refresh fails transiently without invalidating the stored token."""


def build_app_scope_card(app_id: str, missing_scopes: Sequence[str], permission_url: str, *, note: str = "") -> Dict[str, Any]:
    scopes_md = "\n".join(f"- `{s}`" for s in missing_scopes[:25])
    if len(missing_scopes) > 25:
        scopes_md += f"\n- ... and {len(missing_scopes) - 25} more"
    elements: List[Dict[str, Any]] = [
        {
            "tag": "div",
            "text": {
                "tag": "lark_md",
                "content": (
                    "The Feishu app needs the following permissions enabled in the Open Platform console before "
                    "user authorization can proceed:\n\n"
                    f"{scopes_md}"
                ),
            },
        },
        {
            "tag": "action",
            "actions": [
                {
                    "tag": "button",
                    "text": {"tag": "plain_text", "content": "Open App Permissions"},
                    "type": "primary",
                    "url": permission_url,
                },
                {
                    "tag": "button",
                    "text": {"tag": "plain_text", "content": "Done"},
                    "type": "default",
                    "value": {
                        "yiCardKind": "app_scope_done",
                        "appId": app_id,
                        "missingScopes": list(missing_scopes),
                    },
                },
            ],
        },
    ]
    if note:
        elements.append({"tag": "note", "elements": [{"tag": "plain_text", "content": note[:200]}]})
    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": "orange",
            "title": {"tag": "plain_text", "content": "App Permissions Required"},
        },
        "elements": elements,
    }


def build_oauth_device_card(
    verification_url: str,
    user_code: str,
    scopes: Sequence[str],
    expires_in: int,
) -> Dict[str, Any]:
    scope_preview = ", ".join(f"`{s}`" for s in scopes[:12])
    if len(scopes) > 12:
        scope_preview += f" (+{len(scopes) - 12} more)"
    minutes = max(1, int(round(expires_in / 60)))
    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {
            "template": "blue",
            "title": {"tag": "plain_text", "content": "Feishu User Authorization Required"},
        },
        "elements": [
            {
                "tag": "div",
                "text": {
                    "tag": "lark_md",
                    "content": (
                        "Authorize your Feishu user identity (UAT) to run Docs, Wiki, Drive, Bitable, "
                        "Sheets, Calendar, and Task tools on your behalf.\n\n"
                        f"**Verification Code**: `{user_code}`\n"
                        f"**Expires in**: ~{minutes} min\n"
                        f"**Requested Scopes**: {scope_preview or 'default user scopes'}"
                    ),
                },
            },
            {
                "tag": "action",
                "actions": [
                    {
                        "tag": "button",
                        "text": {"tag": "plain_text", "content": "Authorize Now"},
                        "type": "primary",
                        "url": verification_url,
                    }
                ],
            },
            {
                "tag": "note",
                "elements": [
                    {
                        "tag": "plain_text",
                        "content": "Only the authorized Owner should complete this authorization.",
                    }
                ],
            },
        ],
    }


def build_oauth_result_card(state: str, detail: str) -> Dict[str, Any]:
    if state == "success":
        template, title = "green", "Feishu User Authorization Complete"
    elif state == "mismatch":
        template, title = "red", "Authorization Rejected: Identity Mismatch"
    elif state == "expired":
        template, title = "grey", "Authorization Link Expired"
    else:
        template, title = "red", "Authorization Failed"
    return {
        "config": {"wide_screen_mode": True, "update_multi": True},
        "header": {"template": template, "title": {"tag": "plain_text", "content": title}},
        "elements": [{"tag": "div", "text": {"tag": "lark_md", "content": detail[:1200]}}],
    }


class UatAuthManager:
    """Manages RFC 8628 Device Flow, per-user refresh locks, token cache, and auto-auth cards."""

    def __init__(self, feishu: FeishuClient, conn: Any, store: Optional[UatTokenStore] = None) -> None:
        self.feishu = feishu
        self.conn = conn
        self.store = store or UatTokenStore()
        self.scope_checker = AppScopeChecker()
        self._mem_cache: Dict[str, Dict[str, Any]] = {}
        self._refresh_locks: Dict[str, asyncio.Lock] = {}
        self._refresh_locks_loop: Optional[asyncio.AbstractEventLoop] = None
        self._last_card_sent: Dict[str, Tuple[float, str]] = {}  # key -> (ts, message_id)
        self._bg_tasks: Set[asyncio.Task[Any]] = set()
        self._device_poll_tasks: Dict[str, asyncio.Task[Any]] = {}
        self._active_device_auth: Dict[str, Dict[str, Any]] = {}
        self._device_auth_locks: Dict[str, asyncio.Lock] = {}
        self._device_auth_locks_loop: Optional[asyncio.AbstractEventLoop] = None
        self._active_chat_id: str = ""
        self._active_user_open_id: str = ""

    def connector_id(self) -> str:
        return (getattr(self.conn, "connector_id", "") or os.environ.get("YCP_CONNECTOR_ID") or "feishu-bot").strip()

    def set_active_context(self, *, chat_id: str = "", user_open_id: str = "") -> None:
        if chat_id:
            self._active_chat_id = chat_id
        if user_open_id:
            self._active_user_open_id = user_open_id

    def known_owner_ids(self) -> List[str]:
        owners: List[str] = []
        seen: Set[str] = set()
        cfg_owner = self.feishu.cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID")
        if cfg_owner:
            seen.add(cfg_owner)
            owners.append(cfg_owner)
        for b in getattr(self.conn, "bindings", []) or []:
            if not isinstance(b, dict):
                continue
            meta = b.get("meta")
            if not isinstance(meta, dict):
                continue
            single = meta.get("ownerOpenId")
            if isinstance(single, str) and single.strip() and single.strip() not in seen:
                seen.add(single.strip())
                owners.append(single.strip())
            multi = meta.get("_ownerIds")
            if isinstance(multi, list):
                for oid in multi:
                    if isinstance(oid, str) and oid.strip() and oid.strip() not in seen:
                        seen.add(oid.strip())
                        owners.append(oid.strip())
        return owners

    def is_owner(self, open_id: str) -> bool:
        if not open_id:
            return False
        return open_id in self.known_owner_ids()

    def default_user_open_id(self, requested: Optional[str] = None) -> str:
        if requested and requested.strip():
            return requested.strip()
        owners = self.known_owner_ids()
        if owners:
            return owners[0]
        # Fall back to any stored UAT metadata for this connector + app
        metas = self.store.list_tokens_meta(self.connector_id(), self.feishu.app_id)
        if metas:
            return str(metas[0].get("userOpenId") or "")
        return self._active_user_open_id

    def _get_refresh_lock(self, key: str) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._refresh_locks_loop is not loop:
            self._refresh_locks.clear()
            self._refresh_locks_loop = loop
        lock = self._refresh_locks.get(key)
        if lock is None:
            lock = asyncio.Lock()
            self._refresh_locks[key] = lock
        return lock

    def _get_device_auth_lock(self, key: str) -> asyncio.Lock:
        loop = asyncio.get_running_loop()
        if self._device_auth_locks_loop is not loop:
            self._device_auth_locks.clear()
            self._device_auth_locks_loop = loop
        lock = self._device_auth_locks.get(key)
        if lock is None:
            lock = asyncio.Lock()
            self._device_auth_locks[key] = lock
        return lock

    async def shutdown(self) -> None:
        tasks = list(self._bg_tasks)
        for t in list(self._device_poll_tasks.values()):
            if t not in tasks:
                tasks.append(t)
        self._device_poll_tasks.clear()
        self._active_device_auth.clear()
        for t in tasks:
            if not t.done():
                t.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        self._bg_tasks.clear()

    def clear_memory_cache(self) -> None:
        self._mem_cache.clear()
        self.scope_checker.invalidate()

    def status_metrics(self) -> Dict[str, Any]:
        """Return strictly redacted UAT summary for `status/report` metrics (ZERO raw tokens)."""
        cid = self.connector_id()
        app_id = self.feishu.app_id
        metas = self.store.list_tokens_meta(cid, app_id if app_id else None)
        if not metas:
            return {
                "uatAuthorized": False,
                "uatUserOpenId": None,
                "uatUserName": None,
                "uatScopeCount": 0,
                "uatExpiresAt": None,
            }
        # Pick primary owner's entry if present, otherwise most recently updated
        owners = set(self.known_owner_ids())
        metas.sort(key=lambda m: (m.get("userOpenId") in owners, int(m.get("updatedAt") or 0)), reverse=True)
        top = metas[0]
        scope_str = str(top.get("scope") or "").strip()
        scope_list = [s for s in scope_str.split() if s and s != "offline_access"]
        return {
            "uatAuthorized": True,
            "uatUserOpenId": top.get("userOpenId"),
            "uatUserName": top.get("userName") or None,
            "uatScopeCount": len(scope_list),
            "uatExpiresAt": int(top.get("expiresAt") or 0) * 1000 if top.get("expiresAt") else None,
        }

    async def push_status_metrics(self, state: str = "ok", detail: str = "") -> None:
        try:
            await self.conn.report_status(state, detail, metrics=self.status_metrics())
        except Exception:
            pass

    async def handle_auth_updated_notification(self, params: Dict[str, Any]) -> None:
        """Triggered when daemon pushes `notifications/auth/updated` after desktop secondaryAuth or revoke."""
        self.clear_memory_cache()
        ev = str(params.get("event") or "")
        detail = "UAT credentials refreshed" if ev == "uat_updated" else "UAT credentials updated"
        await self.push_status_metrics("ok", detail)

    # ---------- RFC 8628 Device Flow HTTP Primitives ----------

    def _basic_auth_header(self) -> str:
        raw = f"{self.feishu.app_id}:{self.feishu.app_secret}".encode("utf-8")
        return "Basic " + base64.b64encode(raw).decode("ascii")

    async def request_device_authorization(self, scopes: Sequence[str]) -> Dict[str, Any]:
        if not self.feishu.app_id or not self.feishu.app_secret:
            raise RuntimeError("Missing Feishu appId or appSecret")
        clean_scopes = [str(s).strip() for s in scopes if str(s).strip()]
        if "offline_access" not in clean_scopes:
            clean_scopes.append("offline_access")
        scope_str = " ".join(dict.fromkeys(clean_scopes))
        accounts_base = derive_accounts_base(self.feishu.domain)
        url = f"{accounts_base}/oauth/v1/device_authorization"
        form_bytes = urllib.parse.urlencode(
            {"client_id": self.feishu.app_id, "scope": scope_str}
        ).encode("utf-8")
        headers = {
            "Authorization": self._basic_auth_header(),
            "Content-Type": "application/x-www-form-urlencoded",
        }
        res = await asyncio.to_thread(
            self.feishu._http_sync,
            "POST",
            url,
            form_bytes,
            headers,
            False,
            None,
            15.0,
        )
        if not isinstance(res, dict) or not res.get("device_code"):
            err = res.get("error_description") or res.get("error") or str(res) if isinstance(res, dict) else str(res)
            raise RuntimeError(f"Feishu device_authorization failed: {err}")
        return {
            "deviceCode": str(res["device_code"]),
            "userCode": str(res.get("user_code") or ""),
            "verificationUri": str(res.get("verification_uri") or res.get("verification_uri_complete") or ""),
            "verificationUriComplete": str(res.get("verification_uri_complete") or res.get("verification_uri") or ""),
            "expiresIn": int(res.get("expires_in") or 240),
            "interval": max(1, int(res.get("interval") or 5)),
            "requestedScopes": [s for s in clean_scopes if s != "offline_access"],
        }

    async def poll_device_token_once(self, device_code: str) -> Dict[str, Any]:
        url = f"{self.feishu.domain}/open-apis/authen/v2/oauth/token"
        body = {
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            "device_code": device_code,
            "client_id": self.feishu.app_id,
            "client_secret": self.feishu.app_secret,
        }
        try:
            res = await asyncio.to_thread(self.feishu._http_sync, "POST", url, body, None, False, None, 15.0)
        except FeishuHttpError as exc:
            try:
                res = json.loads(exc.body)
            except Exception:
                raise
        if not isinstance(res, dict):
            return {"status": "error", "error": "invalid_response"}
        if res.get("access_token"):
            return {"status": "ok", "token": res}
        err = str(res.get("error") or "").strip().lower()
        if err in ("authorization_pending", "slow_down", "access_denied", "expired_token", "invalid_grant"):
            return {"status": err, "description": str(res.get("error_description") or err)}
        code = res.get("code")
        if code == 20003:
            return {"status": "authorization_pending"}
        return {"status": "error", "error": err or str(res.get("msg") or "oauth_error")}

    async def fetch_uat_user_info(self, access_token: str) -> Tuple[str, str]:
        res = await self.feishu.api("GET", "/open-apis/authen/v1/user_info", token_override=access_token)
        data = res.get("data") or {}
        open_id = str(data.get("open_id") or "")
        name = str(data.get("name") or data.get("en_name") or "")
        return open_id, name

    async def persist_new_token(
        self,
        token_resp: Dict[str, Any],
        *,
        expected_open_id: Optional[str] = None,
    ) -> Dict[str, Any]:
        access_token = str(token_resp.get("access_token") or "")
        if not access_token:
            raise RuntimeError("OAuth token response missing access_token")
        actual_open_id, user_name = await self.fetch_uat_user_info(access_token)
        if not actual_open_id:
            raise RuntimeError("Failed to verify Feishu user open_id from /authen/v1/user_info")
        if expected_open_id and actual_open_id != expected_open_id:
            raise PermissionError(
                f"Identity mismatch: expected Owner `{expected_open_id}`, but `{actual_open_id}` completed authorization."
            )
        now = int(time.time())
        expires_in = int(token_resp.get("expires_in") or 7200)
        refresh_exp_in = int(token_resp.get("refresh_token_expires_in") or 30 * 86400)
        record = {
            "accessToken": access_token,
            "refreshToken": str(token_resp.get("refresh_token") or ""),
            "scope": str(token_resp.get("scope") or ""),
            "expiresAt": now + expires_in,
            "refreshExpiresAt": now + refresh_exp_in,
            "userOpenId": actual_open_id,
            "userName": user_name,
        }
        cid = self.connector_id()
        self.store.save_token(cid, self.feishu.app_id, actual_open_id, record)
        self._mem_cache[f"{cid}:{self.feishu.app_id}:{actual_open_id}"] = record
        return record

    async def refresh_token_locked(self, user_open_id: str, *, force: bool = False) -> Optional[Dict[str, Any]]:
        """Single-flight refresh protecting Feishu's single-use rotating refresh_token."""
        cid = self.connector_id()
        app_id = self.feishu.app_id
        key = f"{cid}:{app_id}:{user_open_id}"
        async with self._get_refresh_lock(key):
            rec = self._mem_cache.get(key) or self.store.load_token(cid, app_id, user_open_id)
            if not rec:
                return None
            now = int(time.time())
            if not force and rec.get("accessToken") and int(rec.get("expiresAt") or 0) > now + REFRESH_EARLY_SEC:
                self._mem_cache[key] = rec
                return rec
            refresh_tok = str(rec.get("refreshToken") or "")
            if not refresh_tok:
                return None

            url = f"{self.feishu.domain}/open-apis/authen/v2/oauth/token"
            body = {
                "grant_type": "refresh_token",
                "refresh_token": refresh_tok,
                "client_id": app_id,
                "client_secret": self.feishu.app_secret,
            }
            # Single-attempt refresh: Feishu refresh_token is single-use rotating, so never
            # blindly replay it on ambiguous/transient failures or wipe the stored token.
            http_status: Optional[int] = None
            try:
                res = await asyncio.to_thread(self.feishu._http_sync, "POST", url, body, None, False, None, 15.0)
            except FeishuHttpError as exc:
                http_status = exc.status_code
                try:
                    res = json.loads(exc.body)
                except Exception:
                    res = None
                if isinstance(res, dict) and res.get("code") in TRANSIENT_REFRESH_CODES:
                    msg = f"Transient Feishu UAT refresh error (code {res.get('code')}): {res.get('msg') or res.get('error') or ''}"
                    sys.stderr.write(f"[feishu-bot] {msg}\n")
                    raise UatTransientRefreshError(msg) from exc
                if http_status >= 500 or http_status in (408, 429):
                    msg = f"Transient Feishu UAT refresh HTTP {http_status}"
                    sys.stderr.write(f"[feishu-bot] {msg} for {user_open_id}\n")
                    raise UatTransientRefreshError(msg) from exc
                err_str = str(res.get("error") or "").strip().lower() if isinstance(res, dict) else ""
                code = res.get("code") if isinstance(res, dict) else None
                if code in FATAL_REFRESH_CODES or err_str in FATAL_REFRESH_ERRORS:
                    self.store.delete_token(cid, app_id, user_open_id)
                    self._mem_cache.pop(key, None)
                    return None
                msg = f"Transient Feishu UAT refresh HTTP {http_status}"
                sys.stderr.write(f"[feishu-bot] {msg} for {user_open_id}\n")
                raise UatTransientRefreshError(msg) from exc
            except (urllib.error.URLError, TimeoutError, OSError) as exc:
                msg = f"Transient network error refreshing Feishu UAT: {redact_urls_in_text(str(exc))}"
                sys.stderr.write(f"[feishu-bot] {msg}\n")
                raise UatTransientRefreshError(msg) from exc

            if isinstance(res, dict) and res.get("access_token"):
                now2 = int(time.time())
                updated = dict(rec)
                updated["accessToken"] = str(res["access_token"])
                if res.get("refresh_token"):
                    updated["refreshToken"] = str(res["refresh_token"])
                if res.get("scope"):
                    updated["scope"] = str(res["scope"])
                updated["expiresAt"] = now2 + int(res.get("expires_in") or 7200)
                if res.get("refresh_token_expires_in"):
                    updated["refreshExpiresAt"] = now2 + int(res["refresh_token_expires_in"])
                self.store.save_token(cid, app_id, user_open_id, updated)
                self._mem_cache[key] = updated
                return updated

            if isinstance(res, dict):
                code = res.get("code", 0)
                err_str = str(res.get("error") or "").strip().lower()
                if code in FATAL_REFRESH_CODES or err_str in FATAL_REFRESH_ERRORS:
                    self.store.delete_token(cid, app_id, user_open_id)
                    self._mem_cache.pop(key, None)
                    return None
                msg = f"Transient UAT refresh failure ({code}): {res.get('msg') or res.get('error') or 'unknown'}"
                sys.stderr.write(f"[feishu-bot] {msg} for {user_open_id}\n")
                raise UatTransientRefreshError(msg)

            msg = "Transient UAT refresh failure: unexpected non-object response"
            sys.stderr.write(f"[feishu-bot] {msg} for {user_open_id}\n")
            raise UatTransientRefreshError(msg)

    async def get_valid_uat(self, user_open_id: Optional[str] = None, *, force_refresh: bool = False) -> Tuple[Optional[str], str, List[str]]:
        """Return `(access_token_or_None, resolved_user_open_id, granted_scopes)`."""
        uid = self.default_user_open_id(user_open_id)
        if not uid:
            return None, "", []
        cid = self.connector_id()
        app_id = self.feishu.app_id
        key = f"{cid}:{app_id}:{uid}"
        rec = self._mem_cache.get(key) or self.store.load_token(cid, app_id, uid)
        if not rec:
            return None, uid, []
        now = int(time.time())
        if force_refresh or int(rec.get("expiresAt") or 0) <= now + REFRESH_EARLY_SEC:
            rec = await self.refresh_token_locked(uid, force=force_refresh)
            if not rec:
                return None, uid, []
        self._mem_cache[key] = rec
        scopes = [s for s in str(rec.get("scope") or "").split() if s]
        return str(rec.get("accessToken") or ""), uid, scopes

    def _spawn_bg(self, coro: Any) -> asyncio.Task[Any]:
        t = asyncio.create_task(coro)
        self._bg_tasks.add(t)

        def _done(task: asyncio.Task[Any]) -> None:
            self._bg_tasks.discard(task)
            if not task.cancelled():
                exc = task.exception()
                if exc is not None:
                    sys.stderr.write(f"[feishu-bot] auth bg task error: {redact_urls_in_text(str(exc))}\n")

        t.add_done_callback(_done)
        return t

    def _resolve_owner_dm_chat(self, requested_chat_id: Optional[str]) -> str:
        """Return a DM chat_id ONLY when confirmed to be an Owner DM (never a group chat)."""
        cand = (requested_chat_id or "").strip()
        if cand:
            if cand == self._active_chat_id:
                return cand
            if self.feishu._chat_type_cache.get(cand) == "dm" and bool(self.known_owner_ids()):
                return cand
            return ""
        return self._active_chat_id

    async def start_device_auth_nonblocking(
        self,
        scopes: Sequence[str],
        *,
        user_open_id: Optional[str] = None,
        chat_id: Optional[str] = None,
        send_card: bool = True,
        patch_message_id: Optional[str] = None,
        poll_interval_override: Optional[float] = None,
    ) -> Dict[str, Any]:
        """Initiate RFC 8628 Device Flow immediately (<2s) and poll in the background.

        Never blocks MCP tool execution for 55s+, and never sends OAuth cards to group chats.
        """
        target_uid = self.default_user_open_id(user_open_id)
        clean_scopes = list(
            dict.fromkeys(
                str(s).strip()
                for s in scopes
                if str(s).strip() and str(s).strip() != "offline_access"
            )
        )
        if not clean_scopes:
            clean_scopes = all_unique_user_scopes(include_sensitive=False)

        target_chat = self._resolve_owner_dm_chat(chat_id)
        poll_key = target_uid or target_chat or "__default__"

        async with self._get_device_auth_lock(poll_key):
            existing_task = self._device_poll_tasks.get(poll_key)
            existing_info = self._active_device_auth.get(poll_key)
            if existing_task is not None and not existing_task.done():
                if (
                    existing_info is not None
                    and not patch_message_id
                    and time.monotonic() < float(existing_info.get("_deadline") or 0.0)
                    and set(clean_scopes).issubset(set(existing_info.get("requestedScopes") or []))
                ):
                    return {k: v for k, v in existing_info.items() if not k.startswith("_")}
                # Cancel superseded poller before spawning a replacement so only 1 poller runs per user
                existing_task.cancel()
                self._device_poll_tasks.pop(poll_key, None)
                self._active_device_auth.pop(poll_key, None)

            dev = await self.request_device_authorization(clean_scopes)
            card_sent = False
            card_msg_id = patch_message_id or ""
            card = build_oauth_device_card(
                dev["verificationUriComplete"],
                dev["userCode"],
                dev["requestedScopes"],
                dev["expiresIn"],
            )

            # M2 security invariant: only deliver auth cards to a verified Owner open_id or confirmed Owner DM chat.
            # When no Owner DM target exists, return `cardSent: False` so the owner authorizes via Desktop UI.
            if send_card and self.feishu.cfg_bool("autoAuthCard", True) and (target_uid or target_chat or card_msg_id):
                cooldown_key = f"oauth:{target_uid or target_chat}"
                now = time.monotonic()
                prev = self._last_card_sent.get(cooldown_key)
                if card_msg_id:
                    try:
                        await self.feishu.update_card(card_msg_id, card)
                        card_sent = True
                    except Exception:
                        card_msg_id = ""
                if not card_sent and prev and (now - prev[0]) < AUTO_AUTH_COOLDOWN_SEC and prev[1]:
                    try:
                        await self.feishu.update_card(prev[1], card)
                        card_msg_id = prev[1]
                        card_sent = True
                    except Exception:
                        card_msg_id = ""
                if not card_sent:
                    try:
                        if target_uid:
                            card_msg_id = await self.feishu.send_message("open_id", target_uid, "interactive", card)
                            card_sent = bool(card_msg_id)
                        elif target_chat:
                            card_msg_id = await self.feishu.send_message("chat_id", target_chat, "interactive", card)
                            card_sent = bool(card_msg_id)
                    except Exception as exc:
                        sys.stderr.write(f"[feishu-bot] failed to send OAuth card: {exc}\n")
                if card_sent and card_msg_id:
                    self._last_card_sent[cooldown_key] = (now, card_msg_id)

            deadline_ts = time.monotonic() + float(dev["expiresIn"])
            result_info: Dict[str, Any] = {
                "status": "authorization_pending",
                "verificationUrl": dev["verificationUriComplete"],
                "userCode": dev["userCode"],
                "expiresIn": dev["expiresIn"],
                "requestedScopes": dev["requestedScopes"],
                "cardSent": card_sent,
                "cardMessageId": card_msg_id or None,
                "message": "User authorization started. Open the verification URL or click Authorize Now in Feishu, then retry.",
            }

            async def _poll_loop() -> None:
                interval = float(poll_interval_override if poll_interval_override is not None else dev["interval"])
                try:
                    while time.monotonic() < deadline_ts:
                        await asyncio.sleep(interval)
                        try:
                            res = await self.poll_device_token_once(dev["deviceCode"])
                        except Exception:
                            continue
                        st = res.get("status")
                        if st == "authorization_pending":
                            continue
                        if st == "slow_down":
                            interval = min(interval + 5.0, 60.0)
                            continue
                        if st == "ok":
                            try:
                                rec = await self.persist_new_token(res["token"], expected_open_id=target_uid or None)
                                if card_msg_id:
                                    await self.feishu.update_card(
                                        card_msg_id,
                                        build_oauth_result_card(
                                            "success",
                                            f"Authorized user **{rec.get('userName') or rec['userOpenId']}** (`{rec['userOpenId']}`). "
                                            "You can now retry your request.",
                                        ),
                                    )
                                await self.push_status_metrics("ok", f"UAT authorized ({rec['userOpenId']})")
                            except PermissionError as mismatch:
                                if card_msg_id:
                                    await self.feishu.update_card(
                                        card_msg_id,
                                        build_oauth_result_card("mismatch", str(mismatch)),
                                    )
                            except Exception as exc:
                                if card_msg_id:
                                    await self.feishu.update_card(
                                        card_msg_id,
                                        build_oauth_result_card("error", f"Failed to save token: {exc}"),
                                    )
                            return
                        if st in ("access_denied", "expired_token", "invalid_grant", "error"):
                            if card_msg_id:
                                state_name = "expired" if st == "expired_token" else "error"
                                await self.feishu.update_card(
                                    card_msg_id,
                                    build_oauth_result_card(state_name, f"Authorization stopped: {res.get('description') or st}"),
                                )
                            return
                    if card_msg_id:
                        await self.feishu.update_card(
                            card_msg_id,
                            build_oauth_result_card("expired", "The authorization request expired. Trigger it again when ready."),
                        )
                finally:
                    cur = asyncio.current_task()
                    if cur is not None and self._device_poll_tasks.get(poll_key) is cur:
                        self._device_poll_tasks.pop(poll_key, None)
                        self._active_device_auth.pop(poll_key, None)

            task = self._spawn_bg(_poll_loop())
            if isinstance(task, asyncio.Task):
                self._device_poll_tasks[poll_key] = task
                self._active_device_auth[poll_key] = {**result_info, "_deadline": deadline_ts}

                def _cleanup_poll(t: asyncio.Task[Any]) -> None:
                    if self._device_poll_tasks.get(poll_key) is t:
                        self._device_poll_tasks.pop(poll_key, None)
                        self._active_device_auth.pop(poll_key, None)

                task.add_done_callback(_cleanup_poll)

            return result_info

    async def handle_app_scope_missing(
        self,
        missing_scopes: Sequence[str],
        *,
        chat_id: Optional[str] = None,
        user_open_id: Optional[str] = None,
    ) -> Dict[str, Any]:
        perm_url = build_app_permission_url(self.feishu.domain, self.feishu.app_id, missing_scopes, token_type="user")
        card_sent = False
        target_uid = self.default_user_open_id(user_open_id)
        target_chat = self._resolve_owner_dm_chat(chat_id)
        if self.feishu.cfg_bool("autoAuthCard", True) and (target_uid or target_chat):
            card = build_app_scope_card(self.feishu.app_id, missing_scopes, perm_url)
            try:
                if target_uid:
                    await self.feishu.send_message("open_id", target_uid, "interactive", card)
                    card_sent = True
                elif target_chat:
                    await self.feishu.send_message("chat_id", target_chat, "interactive", card)
                    card_sent = True
            except Exception as exc:
                sys.stderr.write(f"[feishu-bot] failed to send app scope card: {exc}\n")
        return {
            "status": "app_scope_missing",
            "missingScopes": list(missing_scopes),
            "permissionUrl": perm_url,
            "cardSent": card_sent,
            "guidance": "Enable the missing app permissions in Feishu Open Platform console, publish a version, and click Done.",
        }

    async def handle_app_scope_done_background(
        self,
        *,
        message_id: str,
        missing_scopes: Sequence[str],
        operator_open_id: str,
    ) -> None:
        """Background handler for `yiCardKind: "app_scope_done"` (invoked after <300ms immediate toast ACK)."""
        self.scope_checker.invalidate(self.feishu.app_id)
        still_missing = await self.scope_checker.missing_app_scopes(self.feishu, missing_scopes, token_type="user")
        if still_missing:
            perm_url = build_app_permission_url(self.feishu.domain, self.feishu.app_id, still_missing, token_type="user")
            card = build_app_scope_card(
                self.feishu.app_id,
                still_missing,
                perm_url,
                note=f"Still missing {len(still_missing)} permission(s). Publish a new app version after enabling.",
            )
            if message_id:
                try:
                    await self.feishu.update_card(message_id, card)
                except Exception:
                    pass
            return
        # App scopes are now granted: chain directly into UAT Device Flow and PATCH the same card!
        await self.start_device_auth_nonblocking(
            missing_scopes,
            user_open_id=operator_open_id,
            send_card=True,
            patch_message_id=message_id or None,
        )

    async def invoke_with_auth(
        self,
        *,
        auth_mode: str,
        required_scopes: Sequence[str],
        fn: Callable[[Optional[str]], Any],
        user_open_id: Optional[str] = None,
    ) -> Any:
        """Unified auth wrapper supporting `tat`, `uat`, and `uat_or_tat` with auto-refresh and 99991672/99991679 guidance."""
        if auth_mode == "tat":
            try:
                return await fn(None)
            except FeishuApiError as exc:
                if exc.code == APP_SCOPE_MISSING_CODE:
                    missing = exc.missing_scopes or list(required_scopes)
                    return await self.handle_app_scope_missing(missing, user_open_id=user_open_id)
                raise

        token, uid, granted = await self.get_valid_uat(user_open_id)
        if not token:
            if auth_mode == "uat_or_tat":
                try:
                    return await fn(None)
                except FeishuApiError as exc:
                    if exc.code == APP_SCOPE_MISSING_CODE:
                        return await self.handle_app_scope_missing(exc.missing_scopes or list(required_scopes), user_open_id=user_open_id)
                    if exc.code == USER_SCOPE_MISSING_CODE:
                        return await self.start_device_auth_nonblocking(exc.missing_scopes or list(required_scopes), user_open_id=uid)
                    raise
            # Mandatory UAT missing -> check app scopes first, then initiate Device Flow non-blocking
            missing_app = await self.scope_checker.missing_app_scopes(self.feishu, required_scopes, token_type="user")
            if missing_app:
                return await self.handle_app_scope_missing(missing_app, user_open_id=uid)
            return await self.start_device_auth_nonblocking(required_scopes, user_open_id=uid)

        # Check if stored token already lacks explicitly required scopes
        if required_scopes and granted:
            missing_user = [s for s in required_scopes if s not in granted]
            if missing_user:
                missing_app = await self.scope_checker.missing_app_scopes(self.feishu, missing_user, token_type="user")
                if missing_app:
                    return await self.handle_app_scope_missing(missing_app, user_open_id=uid)
                return await self.start_device_auth_nonblocking(list(dict.fromkeys([*granted, *missing_user])), user_open_id=uid)

        for attempt in range(2):
            try:
                return await fn(token)
            except FeishuApiError as exc:
                if exc.code in (99991668, 99991677) and attempt == 0:
                    new_tok, uid, _ = await self.get_valid_uat(uid, force_refresh=True)
                    if new_tok:
                        token = new_tok
                        continue
                    return await self.start_device_auth_nonblocking(required_scopes, user_open_id=uid)
                if exc.code == APP_SCOPE_MISSING_CODE:
                    return await self.handle_app_scope_missing(exc.missing_scopes or list(required_scopes), user_open_id=uid)
                if exc.code == USER_SCOPE_MISSING_CODE:
                    return await self.start_device_auth_nonblocking(exc.missing_scopes or list(required_scopes), user_open_id=uid)
                raise
        raise RuntimeError("UAT invocation failed after refresh retry")


# ---------- Desktop CLI `--auth` and `--revoke-uat` Drivers ----------


async def run_cli_auth_flow(feishu: FeishuClient, conn: Any) -> int:
    """Interactive secondary OAuth Device Flow for desktop `<ConnectorAuthPanel mode='secondary_oauth' />`."""
    ch = AuthChannel()
    if not feishu.app_id or not feishu.app_secret:
        ch.emit_error("App ID and App Secret must be saved before authorizing Feishu User Identity (UAT).", retryable=False)
        return 1
    try:
        _ = feishu.domain
    except ValueError as exc:
        ch.emit_error(str(exc), retryable=False)
        return 1

    mgr = UatAuthManager(feishu, conn)
    scopes = all_unique_user_scopes(include_sensitive=False)
    try:
        dev = await mgr.request_device_authorization(scopes)
    except Exception as exc:
        ch.emit_error(f"Failed to start Feishu OAuth Device Flow: {redact_urls_in_text(str(exc))}", retryable=True)
        return 1

    ch.emit_qr(
        qr_content=dev["verificationUriComplete"],
        verification_url=dev["verificationUriComplete"],
        user_code=dev["userCode"],
        expires_in_sec=dev["expiresIn"],
        hint="Scan the QR code with Feishu or open the verification link in your browser to authorize.",
        message="Waiting for Feishu user authorization...",
    )

    interval = float(dev["interval"])
    if os.environ.get("YI_FEISHU_ALLOW_LOOPBACK_HTTP") == "1":
        interval = min(interval, 0.25)
    deadline = time.monotonic() + float(dev["expiresIn"])
    expected_owner = feishu.cfg_str("ownerOpenId", "FEISHU_OWNER_OPEN_ID")

    while time.monotonic() < deadline:
        await asyncio.sleep(interval)
        try:
            res = await mgr.poll_device_token_once(dev["deviceCode"])
        except Exception as exc:
            ch.emit_error(f"Polling Feishu OAuth token failed: {redact_urls_in_text(str(exc))}", retryable=True)
            return 1
        st = res.get("status")
        if st == "authorization_pending":
            continue
        if st == "slow_down":
            interval = min(interval + 5.0, 60.0)
            continue
        if st == "ok":
            try:
                rec = await mgr.persist_new_token(res["token"], expected_open_id=expected_owner or None)
            except Exception as exc:
                ch.emit_error(str(exc), retryable=True)
                return 1
            label = rec.get("userName") or rec["userOpenId"]
            scope_cnt = len([s for s in str(rec.get("scope") or "").split() if s and s != "offline_access"])
            # Strictly emit EMPTY configPatch={} so UAT secrets are NEVER persisted into bots.db!
            ch.emit_confirmed(
                config_patch={},
                account_label=f"{label} ({rec['userOpenId']})",
                detail=f"User identity authorized ({scope_cnt} scopes, token {mask_token(rec.get('accessToken'))}).",
                owner_hint={"id": rec["userOpenId"], "label": label},
                message="Feishu user authorization completed and active immediately.",
            )
            return 0
        if st == "expired_token":
            ch.emit_expired("Feishu authorization code expired. Click Retry to generate a new code.")
            return 1
        if st == "access_denied":
            ch.emit_cancelled("Feishu user authorization was denied.")
            return 1
        ch.emit_error(f"Feishu OAuth failed: {res.get('description') or res.get('error') or st}", retryable=True)
        return 1

    ch.emit_expired("Feishu authorization timed out.")
    return 1


def run_cli_revoke_uat(feishu: FeishuClient, conn: Any) -> int:
    store = UatTokenStore()
    cid = (getattr(conn, "connector_id", "") or os.environ.get("YCP_CONNECTOR_ID") or "feishu-bot").strip()
    user_oid = os.environ.get("YCP_REVOKE_USER_OPEN_ID", "").strip() or None
    removed = store.delete_all_for_connector(cid, user_open_id=user_oid)
    print(json.dumps({"ok": True, "revoked": True, "removed": removed}))
    return 0
