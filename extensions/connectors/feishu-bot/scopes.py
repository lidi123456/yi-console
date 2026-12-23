"""Feishu / Lark Open Platform scope mappings, sensitive scope guards, and cached App Scope checker.

Defines the full Feishu Open Platform scope catalog:
- 108+ fine-grained action -> user scope mappings (`TOOL_SCOPES`)
- 20 required application scopes (`REQUIRED_APP_SCOPES`)
- 4 high-sensitivity scopes excluded from batch OAuth authorization (`SENSITIVE_SCOPES`)
- `AppScopeChecker` with 5-minute TTL cache via `/open-apis/application/v6/applications/{app_id}/scopes`
"""

from __future__ import annotations

import time
import urllib.parse
from typing import Any, Dict, FrozenSet, Iterable, List, Optional, Sequence, Set, Tuple

REQUIRED_APP_SCOPES: Tuple[str, ...] = (
    "application:application:self_manage",
    "cardkit:card:read",
    "cardkit:card:write",
    "contact:contact.base:readonly",
    "contact:user.base:readonly",
    "docx:document:readonly",
    "im:chat:read",
    "im:chat.members:read",
    "im:message",
    "im:message.group_at_msg:readonly",
    "im:message.p2p_msg:readonly",
    "im:message.pins:read",
    "im:message.pins:write_only",
    "im:message.reactions:read",
    "im:message.reactions:write_only",
    "im:message:readonly",
    "im:message:recall",
    "im:message:send_as_bot",
    "im:message:update",
    "im:resource",
)

SENSITIVE_SCOPES: FrozenSet[str] = frozenset(
    {
        "im:message.send_as_user",
        "space:document:delete",
        "calendar:calendar.event:delete",
        "base:table:delete",
    }
)

# 108+ action-level scope keys covering all 11 business domains (IM, Docs, Search, Wiki, Drive+Perm,
# Bitable, Sheets, Calendar, Tasks v2, Contacts, OAuth)
TOOL_SCOPES: Dict[str, Tuple[str, ...]] = {
    # 1. IM / Chat / Reactions / Media
    "im.chat.list": ("im:chat:read",),
    "im.chat.search": ("im:chat:read",),
    "im.chat.get": ("im:chat:read",),
    "im.chat.members": ("im:chat.members:read",),
    "im.message.list_bot": ("im:message:readonly",),
    "im.message.list_user": (
        "im:chat:read",
        "im:message:readonly",
        "im:message.group_msg:get_as_user",
        "im:message.p2p_msg:get_as_user",
    ),
    "im.message.thread_user": (
        "im:chat:read",
        "im:message:readonly",
        "im:message.group_msg:get_as_user",
        "im:message.p2p_msg:get_as_user",
    ),
    "im.message.search": (
        "search:message",
        "im:message:readonly",
        "im:chat:read",
        "im:message.group_msg:get_as_user",
        "im:message.p2p_msg:get_as_user",
    ),
    "im.resource.fetch_bot": ("im:resource",),
    "im.resource.fetch_user": (
        "im:message:readonly",
        "im:message.group_msg:get_as_user",
        "im:message.p2p_msg:get_as_user",
    ),
    "im.reactions.list": ("im:message.reactions:read",),
    "im.reactions.add": ("im:message.reactions:write_only",),
    "im.reactions.remove": ("im:message.reactions:write_only",),
    "im.message.send_bot": ("im:message:send_as_bot",),
    "im.message.send_media": ("im:resource", "im:message:send_as_bot"),
    "im.message.update": ("im:message:update",),
    "im.message.pin": ("im:message.pins:write_only",),
    "im.message.unpin": ("im:message.pins:write_only",),
    "im.message.send_user": ("im:message", "im:message.send_as_user"),
    "im.message.reply_user": ("im:message", "im:message.send_as_user"),
    "im.message.recall": ("im:message:recall",),
    # 2. Docs
    "doc.fetch": ("docx:document:readonly", "wiki:node:read"),
    "doc.create": (
        "docx:document:create",
        "docx:document:readonly",
        "docx:document:write_only",
        "wiki:node:create",
        "wiki:node:read",
        "docs:document.media:upload",
        "board:whiteboard:node:create",
    ),
    "doc.update": (
        "docx:document:create",
        "docx:document:readonly",
        "docx:document:write_only",
        "board:whiteboard:node:create",
    ),
    "doc.overwrite": (
        "docx:document:create",
        "docx:document:readonly",
        "docx:document:write_only",
        "board:whiteboard:node:create",
    ),
    "doc.delete_range": (
        "docx:document:readonly",
        "docx:document:write_only",
    ),
    "doc.comments.list": ("wiki:node:read", "docs:document.comment:read"),
    "doc.comments.list_replies": ("wiki:node:read", "docs:document.comment:read"),
    "doc.comments.create": ("wiki:node:read", "docs:document.comment:create"),
    "doc.comments.reply": ("wiki:node:read", "docs:document.comment:create"),
    "doc.comments.patch": ("wiki:node:read", "docs:document.comment:update"),
    "doc.media.download": ("docs:document.media:download", "board:whiteboard:node:read"),
    "doc.media.insert": ("docx:document:write_only", "docs:document.media:upload"),
    # 3. Search & 4. Wiki
    "search.doc_wiki": ("search:docs:read",),
    "wiki.space.list": ("wiki:space:retrieve",),
    "wiki.space.get": ("wiki:space:read",),
    "wiki.space.create": ("wiki:space:write_only",),
    "wiki.node.list": ("wiki:node:retrieve",),
    "wiki.node.get": ("wiki:node:read",),
    "wiki.node.create": ("wiki:node:create",),
    "wiki.node.move": ("wiki:node:move",),
    "wiki.node.copy": ("wiki:node:copy",),
    # 5. Drive & Perm
    "drive.file.list": ("space:document:retrieve",),
    "drive.file.get_meta": ("drive:drive.metadata:readonly",),
    "drive.file.download": ("drive:file:download",),
    "drive.file.upload": ("drive:file:upload",),
    "drive.file.mkdir": ("drive:file:upload", "space:document:retrieve"),
    "drive.file.copy": ("docs:document:copy",),
    "drive.file.move": ("space:document:move",),
    "drive.file.delete": ("space:document:delete",),
    "drive.perm.list": ("docs:permission.member:readonly",),
    "drive.perm.create": ("docs:permission.member:create",),
    "drive.perm.update": ("docs:permission.member:update",),
    "drive.perm.delete": ("docs:permission.member:delete",),
    # 6. Bitable / Base
    "bitable.app.get": ("base:app:read",),
    "bitable.app.list": ("space:document:retrieve",),
    "bitable.app.create": ("base:app:create",),
    "bitable.app.patch": ("base:app:update",),
    "bitable.app.copy": ("base:app:copy",),
    "bitable.table.list": ("base:table:read",),
    "bitable.table.create": ("base:table:create",),
    "bitable.table.batch_create": ("base:table:create",),
    "bitable.table.patch": ("base:table:update",),
    "bitable.table.delete": ("base:table:delete",),
    "bitable.field.list": ("base:field:read",),
    "bitable.field.create": ("base:field:create", "base:field:read"),
    "bitable.field.update": ("base:field:update", "base:field:read"),
    "bitable.field.delete": ("base:field:delete",),
    "bitable.record.list": ("base:record:retrieve",),
    "bitable.record.create": ("base:record:create",),
    "bitable.record.update": ("base:record:update",),
    "bitable.record.batch_create": ("base:record:create",),
    "bitable.record.batch_update": ("base:record:update",),
    "bitable.record.delete": ("base:record:delete",),
    "bitable.record.batch_delete": ("base:record:delete",),
    "bitable.view.list": ("base:view:read",),
    "bitable.view.get": ("base:view:read",),
    "bitable.view.create": ("base:view:write_only",),
    "bitable.view.patch": ("base:view:write_only",),
    "bitable.view.delete": ("base:view:write_only",),
    # 7. Sheets
    "sheet.info": ("sheets:spreadsheet.meta:read", "sheets:spreadsheet:read"),
    "sheet.read": ("sheets:spreadsheet.meta:read", "sheets:spreadsheet:read"),
    "sheet.find": ("sheets:spreadsheet.meta:read", "sheets:spreadsheet:read"),
    "sheet.export": ("sheets:spreadsheet.meta:read", "docs:document:export"),
    "sheet.create": ("sheets:spreadsheet:create", "sheets:spreadsheet:write_only"),
    "sheet.write": ("sheets:spreadsheet.meta:read", "sheets:spreadsheet:write_only"),
    "sheet.append": ("sheets:spreadsheet.meta:read", "sheets:spreadsheet:write_only"),
    # 8. Calendar
    "calendar.list": ("calendar:calendar:read",),
    "calendar.get": ("calendar:calendar:read",),
    "calendar.primary": ("calendar:calendar:read",),
    "calendar.freebusy": ("calendar:calendar.free_busy:read",),
    "calendar.event.list": ("calendar:calendar.event:read",),
    "calendar.event.get": ("calendar:calendar.event:read",),
    "calendar.event.search": ("calendar:calendar.event:read",),
    "calendar.event.instances": ("calendar:calendar.event:read",),
    "calendar.event.instance_view": ("calendar:calendar.event:read",),
    "calendar.event.create": ("calendar:calendar.event:create",),
    "calendar.event.patch": ("calendar:calendar.event:update",),
    "calendar.event.reply": ("calendar:calendar.event:reply",),
    "calendar.event.delete": ("calendar:calendar.event:delete",),
    "calendar.attendee.list": ("calendar:calendar.event:read",),
    "calendar.attendee.create": ("calendar:calendar.event:update",),
    # 9. Tasks v2
    "task.get": ("task:task:read",),
    "task.list": ("task:task:read",),
    "task.create": ("task:task:write",),
    "task.patch": ("task:task:write",),
    "task.add_members": ("task:task:write",),
    "task.append_steps": ("task:task:write",),
    "task.tasklist.get": ("task:tasklist:read",),
    "task.tasklist.list": ("task:tasklist:read",),
    "task.tasklist.tasks": ("task:tasklist:read", "task:task:read"),
    "task.tasklist.create": ("task:tasklist:write",),
    "task.tasklist.patch": ("task:tasklist:write",),
    "task.tasklist.add_members": ("task:tasklist:write",),
    "task.subtask.list": ("task:task:read",),
    "task.subtask.create": ("task:task:write",),
    "task.section.get": ("task:tasklist:read",),
    "task.section.list": ("task:tasklist:read",),
    "task.section.tasks": ("task:tasklist:read", "task:task:read"),
    "task.section.create": ("task:tasklist:write",),
    "task.section.patch": ("task:tasklist:write",),
    "task.comment.get": ("task:comment:read",),
    "task.comment.list": ("task:comment:read",),
    "task.comment.create": ("task:comment:write",),
    "task.attachment.upload": ("task:attachment:write", "task:task:write"),
    "task.agent.register": ("task:task:write",),
    "task.agent.update_profile": ("task:task:write",),
    # 10 & 11. Contacts & AskUser
    "contact.user.get": ("contact:contact.base:readonly", "contact:user.base:readonly"),
    "contact.user.batch": ("contact:user.basic_profile:readonly",),
    "contact.user.search": ("contact:user:search",),
    "card.ask_user": ("cardkit:card:write", "im:message:send_as_bot"),
}


def all_unique_user_scopes(*, include_sensitive: bool = False) -> List[str]:
    """Return sorted unique user scopes from `TOOL_SCOPES`, excluding `SENSITIVE_SCOPES` by default."""
    seen: Set[str] = set()
    for scs in TOOL_SCOPES.values():
        for s in scs:
            if not include_sensitive and s in SENSITIVE_SCOPES:
                continue
            seen.add(s)
    return sorted(seen)


def filter_non_sensitive_scopes(scopes: Iterable[str]) -> List[str]:
    out: List[str] = []
    seen: Set[str] = set()
    for s in scopes:
        t = str(s).strip()
        if not t or t in SENSITIVE_SCOPES or t in seen:
            continue
        seen.add(t)
        out.append(t)
    return out


def scopes_for_action(action_key: str) -> Tuple[str, ...]:
    return TOOL_SCOPES.get(action_key, ())


def build_app_permission_url(domain: str, app_id: str, missing_scopes: Sequence[str], token_type: str = "user") -> str:
    base = domain.rstrip("/")
    parsed = urllib.parse.urlparse(base)
    host = parsed.netloc or "open.feishu.cn"
    scheme = parsed.scheme or "https"
    q = urllib.parse.quote(",".join(missing_scopes), safe="")
    tt = urllib.parse.quote(token_type, safe="")
    aid = urllib.parse.quote(app_id, safe="")
    return f"{scheme}://{host}/app/{aid}/auth?q={q}&token_type={tt}"


class AppScopeChecker:
    """5-minute TTL cache for granted application/user scopes on the Feishu app."""

    def __init__(self, ttl_sec: float = 300.0) -> None:
        self._ttl_sec = ttl_sec
        self._cache: Dict[str, Tuple[float, Set[str], Set[str]]] = {}

    def invalidate(self, app_id: Optional[str] = None) -> None:
        if app_id is None:
            self._cache.clear()
        else:
            self._cache.pop(app_id, None)

    async def get_granted_scopes(self, client: Any) -> Tuple[Set[str], Set[str]]:
        """Return `(tenant_scopes, user_scopes)` granted on the Feishu app (cached 5 min)."""
        app_id = client.app_id
        now = time.monotonic()
        cached = self._cache.get(app_id)
        if cached is not None and now < cached[0]:
            return cached[1], cached[2]

        tenant_scopes: Set[str] = set()
        user_scopes: Set[str] = set()
        try:
            safe_aid = urllib.parse.quote(app_id, safe="")
            res = await client.api("GET", f"/open-apis/application/v6/applications/{safe_aid}/scopes")
            items = ((res.get("data") or {}).get("scopes") or [])
            if isinstance(items, list):
                for item in items:
                    if not isinstance(item, dict):
                        continue
                    name = str(item.get("scope_name") or "").strip()
                    grant = int(item.get("grant_status") or 0)
                    stype = str(item.get("scope_type") or "").strip().lower()
                    if not name or grant != 1:
                        continue
                    if stype == "tenant":
                        tenant_scopes.add(name)
                    elif stype == "user":
                        user_scopes.add(name)
                    else:
                        tenant_scopes.add(name)
                        user_scopes.add(name)
            self._cache[app_id] = (now + self._ttl_sec, tenant_scopes, user_scopes)
        except Exception:
            # If the app lacks `application:application:self_manage`, fail open on preflight
            # and let the actual Feishu API return 99991672/99991679 when needed.
            return set(), set()
        return tenant_scopes, user_scopes

    async def missing_app_scopes(
        self,
        client: Any,
        required: Sequence[str],
        *,
        token_type: str = "user",
    ) -> List[str]:
        if not required:
            return []
        tenant_sc, user_sc = await self.get_granted_scopes(client)
        granted = user_sc if token_type == "user" else tenant_sc
        if not granted:
            return []
        return [s for s in required if s not in granted]
