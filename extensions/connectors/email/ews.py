#!/usr/bin/env python3
"""Zero-dependency Exchange Web Services (EWS SOAP) client for Yi Console's Email connector.

Supports Exchange Server 2013 / 2016 / 2019 / SE over HTTPS with NTLMv2 (+ TLS EPA/CBT) or Basic Auth:
- 1-call first-start baseline (`FindItem` newest DateTimeReceived + server HTTP Date fallback)
- Incremental `FindItem` watermark polling with 2s overlap + bounded `seen_item_ids` deduplication
- Batched `GetItem` fetching structured fields + custom headers (`X-Yi-Console-Bot`, `X-Yi-Console-Msg-Id`)
- `CreateItem` outbound `<t:Message>` in strict `types.xsd` element order (SendAndSaveCopy)
- `FindFolder` (Deep), `FindItem` AQS search with `<m:Restriction>` fallback, `GetAttachment`, `UpdateItem`
- Strict XXE rejection (`<!DOCTYPE` / `<!ENTITY`) and bounded XML/attachment sizes.
"""

from __future__ import annotations

import base64
import email.utils
import hashlib
import math
import mimetypes
import re
import ssl
import uuid
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from html.parser import HTMLParser
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple
from xml.sax.saxutils import escape as xml_escape

from ntlm import NtlmAuthError, NtlmError, NtlmHttpClient

SOAP_NS = "http://schemas.xmlsoap.org/soap/envelope/"
M_NS = "http://schemas.microsoft.com/exchange/services/2006/messages"
T_NS = "http://schemas.microsoft.com/exchange/services/2006/types"

NS_MAP = {"s": SOAP_NS, "m": M_NS, "t": T_NS}

BOT_HEADER_NAME = "X-Yi-Console-Bot"
BOT_HEADER_VALUE = "1"
BOT_MSG_ID_HEADER_NAME = "X-Yi-Console-Msg-Id"

MAX_EWS_XML_BYTES = 8 * 1024 * 1024
MAX_EWS_GET_ITEMS_BATCH = 15

# XML 1.0 illegal control characters (strip before building SOAP payloads).
_XML10_ILLEGAL_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\ufffe\uffff]")
_XXE_FORBIDDEN_RE = re.compile(rb"<!(?:DOCTYPE|ENTITY)\b", re.IGNORECASE)
_ISO_DT_RE = re.compile(
    r"^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(Z|[+-]\d{2}:?\d{2})?$"
)
_MSG_ID_RE = re.compile(r"<[^<>\s\x00-\x1f\x7f]{1,512}>")

# Exchange error codes that represent permanent delivery/request errors vs transient retryable ones.
_EWS_PERMANENT_CODES = frozenset({
    "ErrorInvalidRecipients",
    "ErrorInvalidRecipient",
    "ErrorMessageSizeExceeded",
    "ErrorSchemaValidation",
    "ErrorInvalidPropertyRequest",
    "ErrorMailRecipientNotFound",
    "ErrorInvalidIdMalformed",
    "ErrorItemNotFound",
    "ErrorAccessDenied",
    "ErrorNoRespondingCASInDestinationSite",
})
_EWS_AUTH_CODES = frozenset({
    "ErrorAccessDenied",
    "ErrorImpersonationDenied",
    "ErrorNonExistentMailbox",
})


class EwsError(Exception):
    """Base error for EWS SOAP operations."""

    def __init__(
        self,
        message: str,
        *,
        code: str = "",
        permanent: bool = False,
        retry_after_sec: Optional[int] = None,
    ):
        super().__init__(message)
        self.code = code
        self.permanent = permanent
        self.retry_after_sec = max(1, int(retry_after_sec)) if retry_after_sec is not None else None


def _parse_retry_after_sec(raw: Optional[str]) -> Optional[int]:
    """Parse an HTTP Retry-After header (delta-seconds or HTTP-date) into bounded positive seconds."""
    val = str(raw or "").strip()
    if not val:
        return None
    try:
        secs = float(val)
        if math.isfinite(secs) and secs > 0:
            return max(1, min(86400, int(math.ceil(secs))))
        return None
    except ValueError:
        pass
    try:
        dt = email.utils.parsedate_to_datetime(val)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        delta = (dt.astimezone(timezone.utc) - datetime.now(timezone.utc)).total_seconds()
        if math.isfinite(delta) and delta > 0:
            return max(1, min(86400, int(math.ceil(delta))))
    except Exception:
        pass
    return None


class EwsAuthError(EwsError):
    """Authentication or authorization error (triggers runtime anti-lockout latch)."""

    def __init__(self, message: str, *, code: str = ""):
        super().__init__(message, code=code, permanent=True)


def sanitize_xml_text(text: str) -> str:
    """Strip XML 1.0 illegal control characters and escape XML special characters."""
    cleaned = _XML10_ILLEGAL_RE.sub("", str(text or ""))
    return xml_escape(cleaned)


def sanitize_xml_attr(text: str) -> str:
    cleaned = _XML10_ILLEGAL_RE.sub("", str(text or ""))
    return xml_escape(cleaned, {'"': "&quot;", "'": "&apos;"})


def safe_xml_fromstring(raw: bytes, *, max_bytes: int = MAX_EWS_XML_BYTES) -> ET.Element:
    """Parse XML bytes safely, enforcing a byte cap and rejecting DOCTYPE/ENTITY (XXE/billion laughs)."""
    if len(raw) > max_bytes:
        raise EwsError(f"XML payload exceeds limit ({max_bytes} bytes)")
    if _XXE_FORBIDDEN_RE.search(raw):
        raise EwsError("Rejected XML containing forbidden DOCTYPE or ENTITY declarations", permanent=True)
    try:
        return ET.fromstring(raw)
    except ET.ParseError as exc:
        raise EwsError(f"Malformed EWS XML response: {exc}") from exc


def parse_ews_datetime(raw: str) -> Optional[datetime]:
    """Parse an EWS ISO-8601 timestamp into an aware UTC datetime."""
    text = str(raw or "").strip()
    if not text:
        return None
    m = _ISO_DT_RE.match(text)
    if not m:
        try:
            dt = email.utils.parsedate_to_datetime(text)
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=timezone.utc)
            return dt.astimezone(timezone.utc)
        except Exception:
            return None
    y, mo, d, hh, mm, ss, frac, tz = m.groups()
    micro = int((frac or "0")[:6].ljust(6, "0"))
    dt = datetime(int(y), int(mo), int(d), int(hh), int(mm), int(ss), micro, tzinfo=timezone.utc)
    if tz and tz != "Z":
        tz_clean = tz.replace(":", "")
        sign = 1 if tz_clean[0] == "+" else -1
        off_h = int(tz_clean[1:3])
        off_m = int(tz_clean[3:5])
        tzinfo = timezone(timedelta(minutes=sign * (off_h * 60 + off_m)))
        dt = dt.replace(tzinfo=tzinfo).astimezone(timezone.utc)
    return dt


def format_ews_datetime(dt: datetime) -> str:
    utc = dt.astimezone(timezone.utc) if dt.tzinfo else dt.replace(tzinfo=timezone.utc)
    return utc.strftime("%Y-%m-%dT%H:%M:%SZ")


def http_date_to_ews_iso(http_date: str) -> str:
    """Convert an HTTP Date response header to UTC ISO-8601; falls back to current UTC time."""
    if http_date:
        try:
            dt = email.utils.parsedate_to_datetime(http_date.strip())
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=timezone.utc)
            return format_ews_datetime(dt)
        except Exception:
            pass
    return format_ews_datetime(datetime.now(timezone.utc))


class _SimpleHtmlToText(HTMLParser):
    _SKIP_TAGS = frozenset({"script", "style", "head", "noscript", "title", "template"})
    _HEAD_IMPLICIT_CLOSE_TAGS = frozenset({"head", "title"})
    _BLOCK_TAGS = frozenset(
        {"p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "hr", "pre", "section", "article"}
    )

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self._skip_stack: List[str] = []
        self._parts: List[str] = []

    def handle_starttag(self, tag: str, attrs: Any) -> None:
        low = tag.lower()
        if low == "body":
            while self._skip_stack and self._skip_stack[-1] in self._HEAD_IMPLICIT_CLOSE_TAGS:
                self._skip_stack.pop()
            if "head" in self._skip_stack:
                idx = len(self._skip_stack) - 1 - self._skip_stack[::-1].index("head")
                if all(t in self._HEAD_IMPLICIT_CLOSE_TAGS for t in self._skip_stack[idx:]):
                    del self._skip_stack[idx:]
            return
        if low in self._SKIP_TAGS:
            self._skip_stack.append(low)
            return
        if self._skip_stack:
            return
        if low in self._BLOCK_TAGS:
            self._parts.append("\n")

    def handle_endtag(self, tag: str) -> None:
        low = tag.lower()
        if low in self._SKIP_TAGS:
            if low in self._skip_stack:
                idx = len(self._skip_stack) - 1 - self._skip_stack[::-1].index(low)
                del self._skip_stack[idx:]
            return
        if self._skip_stack:
            return
        if low in self._BLOCK_TAGS:
            self._parts.append("\n")

    def handle_data(self, data: str) -> None:
        if not self._skip_stack and data:
            self._parts.append(data)

    def get_text(self) -> str:
        raw = "".join(self._parts)
        lines = [line.strip() for line in raw.splitlines()]
        out: List[str] = []
        blank = False
        for line in lines:
            if not line:
                if not blank and out:
                    out.append("")
                blank = True
            else:
                out.append(line)
                blank = False
        return "\n".join(out).strip()


def _html_to_text(raw_html: str) -> str:
    p = _SimpleHtmlToText()
    try:
        p.feed(raw_html)
        p.close()
        return p.get_text()
    except Exception:
        return re.sub(r"<[^>]+>", " ", raw_html).strip()


def _strip_angle_brackets(mid: str) -> str:
    val = str(mid or "").strip()
    if val.startswith("<") and val.endswith(">"):
        return val[1:-1].strip()
    return val


@dataclass
class EwsEmailMessage:
    item_id: str
    change_key: str
    folder: str
    message_id: str
    in_reply_to: str
    references: List[str]
    conversation_id: str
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
    bot_msg_id: str = ""
    is_read: bool = False


def _t_text(elem: Optional[ET.Element], path: str) -> str:
    if elem is None:
        return ""
    child = elem.find(path, NS_MAP)
    if child is None or child.text is None:
        return ""
    return child.text.strip()


def _extract_mailbox(elem: Optional[ET.Element]) -> Tuple[str, str]:
    if elem is None:
        return "", ""
    mb = elem.find("t:Mailbox", NS_MAP)
    if mb is None:
        mb = elem
    addr = _t_text(mb, "t:EmailAddress")
    name = _t_text(mb, "t:Name")
    return name, addr


def _extract_mailboxes(parent: Optional[ET.Element]) -> List[str]:
    if parent is None:
        return []
    out: List[str] = []
    seen = set()
    for mb in parent.findall("t:Mailbox", NS_MAP):
        addr = _t_text(mb, "t:EmailAddress")
        if addr and addr.lower() not in seen:
            seen.add(addr.lower())
            out.append(addr)
    return out


def _sanitize_aqs_term(value: str) -> str:
    cleaned = _XML10_ILLEGAL_RE.sub("", str(value or "")).replace('"', " ").replace("\r", " ").replace("\n", " ").strip()
    return cleaned[:200]


def _wrap_soap(body_xml: str, *, server_version: str = "Exchange2013") -> bytes:
    xml = (
        '<?xml version="1.0" encoding="utf-8"?>'
        f'<s:Envelope xmlns:s="{SOAP_NS}" xmlns:m="{M_NS}" xmlns:t="{T_NS}">'
        "<s:Header>"
        f'<t:RequestServerVersion Version="{sanitize_xml_attr(server_version)}"/>'
        "</s:Header>"
        f"<s:Body>{body_xml}</s:Body>"
        "</s:Envelope>"
    )
    return xml.encode("utf-8")


def _folder_id_xml(folder_ref: str, *, resolved_id: Optional[str] = None) -> str:
    if resolved_id:
        return f'<t:FolderId Id="{sanitize_xml_attr(resolved_id)}"/>'
    low = str(folder_ref or "INBOX").strip().lower()
    if low in ("", "inbox"):
        return '<t:DistinguishedFolderId Id="inbox"/>'
    if low in ("sent", "sentitems", "sent items"):
        return '<t:DistinguishedFolderId Id="sentitems"/>'
    if low in ("drafts",):
        return '<t:DistinguishedFolderId Id="drafts"/>'
    if low in ("trash", "deleted", "deleteditems", "deleted items"):
        return '<t:DistinguishedFolderId Id="deleteditems"/>'
    if low in ("junk", "spam", "junkemail"):
        return '<t:DistinguishedFolderId Id="junkemail"/>'
    return f'<t:FolderId Id="{sanitize_xml_attr(folder_ref)}"/>'


class EwsClient:
    """Exchange Web Services SOAP client backed by `NtlmHttpClient`."""

    def __init__(
        self,
        ews_url: str,
        *,
        username: str,
        password: str,
        auth_mode: str = "auto",
        ssl_context: Optional[ssl.SSLContext] = None,
        secret_redactor: Optional[Callable[[str], str]] = None,
    ) -> None:
        self.ews_url = ews_url
        self.username = username
        self.password = password
        self.auth_mode = auth_mode
        self._http = NtlmHttpClient(ews_url, ssl_context=ssl_context)
        self._redact = secret_redactor or (lambda s: s.replace(password, "***") if password else s)
        self._folder_id_cache: Dict[str, str] = {}
        self._known_folder_ids: set[str] = set()
        self._inbox_folder_id: str = ""

    def close(self) -> None:
        self._http.close()

    def consume_fresh_auth_flag(self) -> bool:
        """Return True if the underlying HTTP client completed a fresh NTLM/Basic handshake since last check."""
        return self._http.consume_fresh_auth_flag()

    def _soap_call(
        self,
        body_xml: str,
        *,
        timeout: float = 15.0,
        max_bytes: int = MAX_EWS_XML_BYTES,
    ) -> Tuple[ET.Element, Dict[str, str]]:
        payload = _wrap_soap(body_xml)
        try:
            status, headers, raw = self._http.request(
                "POST",
                payload,
                username=self.username,
                password=self.password,
                auth_mode=self.auth_mode,
                content_type="text/xml; charset=utf-8",
                timeout=timeout,
                max_bytes=max_bytes,
            )
        except NtlmAuthError as exc:
            raise EwsAuthError(self._redact(str(exc)), code=f"HTTP_{exc.status_code}") from None
        except NtlmError as exc:
            raise EwsError(self._redact(str(exc))) from None

        if status == 401 or status == 403:
            raise EwsAuthError(f"Exchange EWS HTTP {status} authentication failed", code=f"HTTP_{status}")
        if status < 200 or status >= 300:
            retry_after = (
                _parse_retry_after_sec(headers.get("retry-after"))
                if status in (429, 503)
                else None
            )
            # Parse SOAP Fault if present for better diagnostics.
            fcode, fault = self._try_extract_fault(raw)
            self._raise_soap_fault(
                fault or f"Exchange EWS HTTP {status}",
                code=fcode or f"HTTP_{status}",
                status=status,
                retry_after_sec=retry_after,
            )

        root = safe_xml_fromstring(raw, max_bytes=max_bytes)
        fault_el = root.find(".//s:Fault", NS_MAP)
        if fault_el is not None:
            fcode, fmsg = self._format_fault_element(fault_el)
            self._raise_soap_fault(fmsg or "EWS SOAP Fault: unknown error", code=fcode, status=200)
        return root, headers

    def _raise_soap_fault(
        self,
        msg: str,
        *,
        code: str,
        status: int = 200,
        retry_after_sec: Optional[int] = None,
    ) -> None:
        # Clear any fresh-auth marker set on the underlying HTTP 200 transport before raising a SOAP fault.
        self._http.consume_fresh_auth_flag()
        safe_msg = self._redact(msg)
        if code in _EWS_AUTH_CODES:
            raise EwsAuthError(safe_msg, code=code)
        is_permanent_http = 400 <= status < 500 and status not in (408, 429)
        raise EwsError(
            safe_msg,
            code=code,
            permanent=(is_permanent_http or code in _EWS_PERMANENT_CODES),
            retry_after_sec=retry_after_sec,
        )

    @staticmethod
    def _format_fault_element(fault_el: ET.Element) -> Tuple[str, str]:
        fcode = (fault_el.findtext("faultcode") or fault_el.findtext("s:faultcode", namespaces=NS_MAP) or "").strip()
        if ":" in fcode:
            fcode = fcode.rsplit(":", 1)[-1].strip()
        fstr = (fault_el.findtext("faultstring") or fault_el.findtext("s:faultstring", namespaces=NS_MAP) or "").strip()

        detail_code = ""
        detail_msg = ""
        violations: List[str] = []
        detail_el = fault_el.find("detail")
        if detail_el is None:
            detail_el = fault_el.find("s:detail", NS_MAP)
        if detail_el is not None:
            for elem in detail_el.iter():
                local = elem.tag.rsplit("}", 1)[-1]
                txt = (elem.text or "").strip()
                if not txt:
                    continue
                if local == "ResponseCode" and not detail_code:
                    detail_code = txt
                elif local == "Message" and not detail_msg:
                    detail_msg = txt
                elif local == "Violation" or (
                    local == "Value" and (elem.attrib.get("Name") or "").lower() == "violation"
                ):
                    violations.append(txt)

        code = detail_code or fcode
        parts: List[str] = []
        if code:
            parts.append(code)
        if fstr:
            parts.append(fstr)
        if detail_msg and detail_msg not in fstr:
            parts.append(detail_msg)
        for v in violations[:2]:
            if v not in fstr and v not in detail_msg:
                parts.append(v)
        return code, (": ".join(parts))[:420]

    def _try_extract_fault(self, raw: bytes) -> Tuple[str, str]:
        if not raw or len(raw) > 256 * 1024:
            return "", ""
        try:
            root = safe_xml_fromstring(raw, max_bytes=256 * 1024)
            fault_el = root.find(".//s:Fault", NS_MAP)
            if fault_el is not None:
                return self._format_fault_element(fault_el)
        except Exception:
            pass
        return "", ""

    @staticmethod
    def _check_response_message(msg_el: Optional[ET.Element]) -> None:
        if msg_el is None:
            raise EwsError("EWS response missing ResponseMessage element")
        rclass = (msg_el.attrib.get("ResponseClass") or "").strip()
        if rclass == "Success":
            return
        rcode = _t_text(msg_el, "m:ResponseCode")
        rtext = _t_text(msg_el, "m:MessageText") or rcode or "EWS operation failed"
        if rcode in _EWS_AUTH_CODES:
            raise EwsAuthError(f"{rcode}: {rtext}", code=rcode)
        raise EwsError(f"{rcode}: {rtext}" if rcode else rtext, code=rcode, permanent=(rcode in _EWS_PERMANENT_CODES))

    def invalidate_folder_cache(self, folder_name: Optional[str] = None) -> None:
        """Clear cached folder ID mappings (all or a specific folder name)."""
        if folder_name is None:
            self._folder_id_cache.clear()
            self._known_folder_ids.clear()
            return
        clean = str(folder_name or "").strip()
        if clean:
            self._known_folder_ids.discard(clean)
            self._folder_id_cache.pop(clean.lower(), None)

    def list_folders(self, *, timeout: float = 15.0) -> List[Dict[str, Any]]:
        raw_nodes: List[Dict[str, Any]] = []
        seen_raw_fids: set[str] = set()
        offset = 0
        for _page in range(5):
            body = (
                '<m:FindFolder Traversal="Deep">'
                "<m:FolderShape>"
                "<t:BaseShape>Default</t:BaseShape>"
                "<t:AdditionalProperties>"
                '<t:FieldURI FieldURI="folder:ParentFolderId"/>'
                "</t:AdditionalProperties>"
                "</m:FolderShape>"
                f'<m:IndexedPageFolderView MaxEntriesReturned="200" Offset="{offset}" BasePoint="Beginning"/>'
                "<m:ParentFolderIds>"
                '<t:DistinguishedFolderId Id="msgfolderroot"/>'
                "</m:ParentFolderIds>"
                "</m:FindFolder>"
            )
            root, _ = self._soap_call(body, timeout=timeout)
            msg_el = root.find(".//m:FindFolderResponseMessage", NS_MAP)
            self._check_response_message(msg_el)
            assert msg_el is not None
            # Count ALL folder types (including Calendar/Contacts/Tasks/SearchFolder) for paging offset,
            # while only ingesting mail folders (<t:Folder>).
            all_folder_elems = msg_el.findall(".//t:Folders/*", NS_MAP)
            if not all_folder_elems:
                all_folder_elems = msg_el.findall(".//m:Folders/*", NS_MAP)
            page_elems = msg_el.findall(".//t:Folder", NS_MAP)
            for f in page_elems:
                fid_el = f.find("t:FolderId", NS_MAP)
                fid = fid_el.attrib.get("Id", "").strip() if fid_el is not None else ""
                if fid:
                    if fid in seen_raw_fids:
                        continue
                    seen_raw_fids.add(fid)
                pfid_el = f.find("t:ParentFolderId", NS_MAP)
                parent_fid = pfid_el.attrib.get("Id", "").strip() if pfid_el is not None else ""
                dname = _t_text(f, "t:DisplayName")
                if not dname:
                    continue
                try:
                    total_count = int(_t_text(f, "t:TotalCount") or "0")
                except ValueError:
                    total_count = 0
                try:
                    unread_count = int(_t_text(f, "t:UnreadCount") or "0")
                except ValueError:
                    unread_count = 0
                raw_nodes.append({
                    "folderId": fid,
                    "parentFolderId": parent_fid,
                    "displayName": dname,
                    "totalCount": total_count,
                    "unreadCount": unread_count,
                })
            rf = msg_el.find("m:RootFolder", NS_MAP)
            includes_last = (
                rf.attrib.get("IncludesLastItemInRange", "true").lower() == "true"
                if rf is not None
                else True
            )
            if includes_last or not all_folder_elems:
                break
            next_offset: Optional[int] = None
            if rf is not None:
                raw_next = rf.attrib.get("IndexedPagingOffset", "").strip()
                if raw_next:
                    try:
                        parsed_next = int(raw_next)
                        if parsed_next > offset:
                            next_offset = parsed_next
                    except ValueError:
                        next_offset = None
            offset = next_offset if next_offset is not None else (offset + len(all_folder_elems))

        # Resolve the distinguished Inbox folder ID once so localized mailboxes (e.g. non-English)
        # still map Inbox and all its subfolders under canonical "INBOX" / "INBOX/...".
        inbox_info: Optional[Dict[str, Any]] = None
        if not self._inbox_folder_id:
            try:
                inbox_info = self.get_folder("INBOX", timeout=min(timeout, 6.0))
                if inbox_info.get("folderId"):
                    self._inbox_folder_id = str(inbox_info["folderId"]).strip()
            except EwsAuthError:
                raise
            except Exception:
                inbox_info = None

        by_id: Dict[str, Dict[str, Any]] = {}
        for node in raw_nodes:
            if node["folderId"]:
                by_id[node["folderId"]] = node

        inbox_fid = self._inbox_folder_id

        def _is_inbox_node(node: Dict[str, Any]) -> bool:
            fid = node["folderId"]
            if inbox_fid and fid and fid == inbox_fid:
                return True
            if not inbox_fid and node["displayName"].lower() == "inbox" and node["parentFolderId"] not in by_id:
                return True
            return False

        def _build_path(node: Dict[str, Any]) -> str:
            segs: List[str] = []
            cur: Optional[Dict[str, Any]] = node
            visited = set()
            for _depth in range(32):
                if cur is None:
                    break
                cid = cur["folderId"]
                if cid and cid in visited:
                    break
                if cid:
                    visited.add(cid)
                if _is_inbox_node(cur):
                    segs.append("INBOX")
                    break
                segs.append(cur["displayName"])
                pfid = cur["parentFolderId"]
                cur = by_id.get(pfid) if pfid else None
            segs.reverse()
            return "/".join(segs) if segs else node["displayName"]

        folders: List[Dict[str, Any]] = []
        display_counts: Dict[str, int] = {}
        for node in raw_nodes:
            dl = node["displayName"].lower()
            display_counts[dl] = display_counts.get(dl, 0) + 1

        self._folder_id_cache.clear()
        self._known_folder_ids.clear()
        has_inbox_entry = False
        for node in raw_nodes:
            is_inbox = _is_inbox_node(node)
            path = "INBOX" if is_inbox else _build_path(node)
            if is_inbox:
                has_inbox_entry = True
            fid = node["folderId"]
            dname = node["displayName"]
            if fid:
                self._known_folder_ids.add(fid)
                self._folder_id_cache[path.lower()] = fid
                if display_counts.get(dname.lower(), 0) == 1:
                    self._folder_id_cache[dname.lower()] = fid
            folders.append({
                "name": path,
                "displayName": dname,
                "path": path,
                "folderId": fid,
                "parentFolderId": node["parentFolderId"],
                "totalCount": node["totalCount"],
                "unreadCount": node["unreadCount"],
                "delimiter": "/",
                "flags": ["\\Inbox"] if is_inbox else [],
            })

        # Ensure INBOX is always discoverable even if FindFolder excluded it or used a distinct ID.
        if not has_inbox_entry and not any(f["path"].lower() == "inbox" for f in folders):
            if inbox_info is None and self._inbox_folder_id:
                inbox_info = {"folderId": self._inbox_folder_id, "displayName": "INBOX", "totalCount": 0, "unreadCount": 0}
            if inbox_info and inbox_info.get("folderId"):
                fid = str(inbox_info["folderId"]).strip()
                dname = str(inbox_info.get("displayName") or "INBOX")
                self._known_folder_ids.add(fid)
                self._folder_id_cache["inbox"] = fid
                if display_counts.get(dname.lower(), 0) == 0:
                    self._folder_id_cache[dname.lower()] = fid
                folders.insert(0, {
                    "name": "INBOX",
                    "displayName": dname,
                    "path": "INBOX",
                    "folderId": fid,
                    "parentFolderId": "",
                    "totalCount": int(inbox_info.get("totalCount") or 0),
                    "unreadCount": int(inbox_info.get("unreadCount") or 0),
                    "delimiter": "/",
                    "flags": ["\\Inbox"],
                })
        return folders

    def resolve_folder_id(self, folder_name: str, *, timeout: float = 10.0) -> Optional[str]:
        clean = str(folder_name or "INBOX").strip()
        low = clean.lower()
        if low in ("", "inbox", "sent", "sentitems", "sent items", "drafts", "trash", "deleted", "deleteditems", "deleted items", "junk", "spam", "junkemail"):
            return None  # Handled by DistinguishedFolderId directly.
        if clean in self._known_folder_ids:
            return clean
        if low in self._folder_id_cache:
            return self._folder_id_cache[low]
        folders = self.list_folders(timeout=timeout)
        # Priority 1: exact case-sensitive folderId
        for f in folders:
            fid = str(f.get("folderId") or "")
            if fid and fid == clean:
                self._known_folder_ids.add(fid)
                return fid
        # Priority 2: exact hierarchical path or name (case-insensitive)
        for f in folders:
            fpath = str(f.get("path") or f.get("name") or "")
            fname = str(f.get("name") or "")
            if fpath.lower() == low or fname.lower() == low:
                fid = str(f.get("folderId") or "")
                if fid:
                    self._folder_id_cache[low] = fid
                    return fid
        # Priority 3: displayName (must be unambiguous)
        disp_matches = [f for f in folders if str(f.get("displayName") or "").lower() == low and f.get("folderId")]
        if len(disp_matches) == 1:
            fid = str(disp_matches[0]["folderId"])
            self._folder_id_cache[low] = fid
            return fid
        if len(disp_matches) > 1:
            paths = ", ".join(str(m.get("path") or m.get("name") or "") for m in disp_matches[:6])
            raise EwsError(
                f"Ambiguous Exchange folder name {clean!r}; specify full path: {paths}",
                code="ErrorFolderNotFound",
                permanent=True,
            )
        raise EwsError(f"Exchange folder {clean!r} not found", code="ErrorFolderNotFound", permanent=True)

    def get_folder(self, folder: str = "INBOX", *, timeout: float = 10.0) -> Dict[str, Any]:
        resolved = self.resolve_folder_id(folder, timeout=timeout)
        body = (
            "<m:GetFolder>"
            "<m:FolderShape><t:BaseShape>Default</t:BaseShape></m:FolderShape>"
            f"<m:FolderIds>{_folder_id_xml(folder, resolved_id=resolved)}</m:FolderIds>"
            "</m:GetFolder>"
        )
        root, headers = self._soap_call(body, timeout=timeout)
        msg_el = root.find(".//m:GetFolderResponseMessage", NS_MAP)
        self._check_response_message(msg_el)
        assert msg_el is not None
        f_el = msg_el.find(".//t:Folder", NS_MAP)
        fid_el = f_el.find("t:FolderId", NS_MAP) if f_el is not None else None
        return {
            "folderId": fid_el.attrib.get("Id", "") if fid_el is not None else "",
            "displayName": _t_text(f_el, "t:DisplayName") or folder,
            "totalCount": int(_t_text(f_el, "t:TotalCount") or "0"),
            "unreadCount": int(_t_text(f_el, "t:UnreadCount") or "0"),
            "serverDate": headers.get("date", ""),
        }

    def baseline_watermark(self, folder: str = "INBOX", *, timeout: float = 15.0) -> Tuple[str, Optional[str]]:
        """1-call baseline: grab newest item's DateTimeReceived (or Exchange HTTP Date if empty)."""
        resolved = self.resolve_folder_id(folder, timeout=timeout)
        body = (
            '<m:FindItem Traversal="Shallow">'
            "<m:ItemShape>"
            "<t:BaseShape>IdOnly</t:BaseShape>"
            "<t:AdditionalProperties>"
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            "</t:AdditionalProperties>"
            "</m:ItemShape>"
            '<m:IndexedPageItemView MaxEntriesReturned="1" Offset="0" BasePoint="Beginning"/>'
            "<m:SortOrder>"
            '<t:FieldOrder Order="Descending">'
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            "</t:FieldOrder>"
            "</m:SortOrder>"
            f"<m:ParentFolderIds>{_folder_id_xml(folder, resolved_id=resolved)}</m:ParentFolderIds>"
            "</m:FindItem>"
        )
        root, headers = self._soap_call(body, timeout=timeout)
        msg_el = root.find(".//m:FindItemResponseMessage", NS_MAP)
        self._check_response_message(msg_el)
        assert msg_el is not None
        item = msg_el.find(".//t:Items/*", NS_MAP)
        if item is not None:
            iid_el = item.find("t:ItemId", NS_MAP)
            iid = iid_el.attrib.get("Id", "") if iid_el is not None else ""
            dt_raw = _t_text(item, "t:DateTimeReceived")
            parsed_dt = parse_ews_datetime(dt_raw)
            if parsed_dt is not None:
                return format_ews_datetime(parsed_dt), iid or None
        return http_date_to_ews_iso(headers.get("date", "")), None

    def poll_new_items(
        self,
        folder: str,
        *,
        watermark_iso: str,
        limit: int = 50,
        offset: int = 0,
        overlap_sec: int = 2,
        timeout: float = 15.0,
    ) -> Tuple[List[Dict[str, str]], bool]:
        """Incremental FindItem query since `watermark_iso - overlap_sec`, sorted oldest-first."""
        resolved = self.resolve_folder_id(folder, timeout=timeout)
        wm_dt = parse_ews_datetime(watermark_iso) or datetime.now(timezone.utc)
        since_iso = format_ews_datetime(wm_dt - timedelta(seconds=max(0, overlap_sec)))
        cap = max(1, min(100, int(limit)))
        off = max(0, int(offset))
        body = (
            '<m:FindItem Traversal="Shallow">'
            "<m:ItemShape>"
            "<t:BaseShape>IdOnly</t:BaseShape>"
            "<t:AdditionalProperties>"
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            '<t:FieldURI FieldURI="item:ItemClass"/>'
            "</t:AdditionalProperties>"
            "</m:ItemShape>"
            f'<m:IndexedPageItemView MaxEntriesReturned="{cap}" Offset="{off}" BasePoint="Beginning"/>'
            "<m:Restriction>"
            "<t:IsGreaterThanOrEqualTo>"
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            f'<t:FieldURIOrConstant><t:Constant Value="{sanitize_xml_attr(since_iso)}"/></t:FieldURIOrConstant>'
            "</t:IsGreaterThanOrEqualTo>"
            "</m:Restriction>"
            "<m:SortOrder>"
            '<t:FieldOrder Order="Ascending">'
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            "</t:FieldOrder>"
            "</m:SortOrder>"
            f"<m:ParentFolderIds>{_folder_id_xml(folder, resolved_id=resolved)}</m:ParentFolderIds>"
            "</m:FindItem>"
        )
        root, _ = self._soap_call(body, timeout=timeout)
        msg_el = root.find(".//m:FindItemResponseMessage", NS_MAP)
        self._check_response_message(msg_el)
        assert msg_el is not None
        rf = msg_el.find("m:RootFolder", NS_MAP)
        includes_last = (rf.attrib.get("IncludesLastItemInRange", "true").lower() == "true") if rf is not None else True
        items: List[Dict[str, str]] = []
        for item in msg_el.findall(".//t:Items/*", NS_MAP):
            iid_el = item.find("t:ItemId", NS_MAP)
            if iid_el is None:
                continue
            iid = iid_el.attrib.get("Id", "").strip()
            if not iid:
                continue
            items.append({
                "id": iid,
                "changeKey": iid_el.attrib.get("ChangeKey", ""),
                "receivedAt": _t_text(item, "t:DateTimeReceived"),
                "itemClass": _t_text(item, "t:ItemClass"),
            })
        return items, (not includes_last)

    def get_items(
        self,
        item_ids: Sequence[str],
        *,
        folder: str = "INBOX",
        max_body_chars: int = 16000,
        timeout: float = 15.0,
    ) -> List[EwsEmailMessage]:
        """Batch-fetch structured message details via EWS GetItem."""
        clean_ids = [str(i).strip() for i in item_ids if str(i).strip()]
        if not clean_ids:
            return []
        out: List[EwsEmailMessage] = []
        for start in range(0, len(clean_ids), MAX_EWS_GET_ITEMS_BATCH):
            batch = clean_ids[start : start + MAX_EWS_GET_ITEMS_BATCH]
            id_xml = "".join(f'<t:ItemId Id="{sanitize_xml_attr(iid)}"/>' for iid in batch)
            body = (
                "<m:GetItem>"
                "<m:ItemShape>"
                "<t:BaseShape>IdOnly</t:BaseShape>"
                "<t:BodyType>Text</t:BodyType>"
                "<t:AdditionalProperties>"
                '<t:FieldURI FieldURI="item:Subject"/>'
                '<t:FieldURI FieldURI="item:Body"/>'
                '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
                '<t:FieldURI FieldURI="item:DateTimeSent"/>'
                '<t:FieldURI FieldURI="item:Importance"/>'
                '<t:FieldURI FieldURI="item:ConversationId"/>'
                '<t:FieldURI FieldURI="item:Attachments"/>'
                '<t:FieldURI FieldURI="item:InternetMessageHeaders"/>'
                '<t:FieldURI FieldURI="message:From"/>'
                '<t:FieldURI FieldURI="message:ReplyTo"/>'
                '<t:FieldURI FieldURI="message:ToRecipients"/>'
                '<t:FieldURI FieldURI="message:CcRecipients"/>'
                '<t:FieldURI FieldURI="message:InternetMessageId"/>'
                '<t:FieldURI FieldURI="item:InReplyTo"/>'
                '<t:FieldURI FieldURI="message:References"/>'
                '<t:FieldURI FieldURI="message:IsRead"/>'
                f'<t:ExtendedFieldURI DistinguishedPropertySetId="InternetHeaders" PropertyName="{BOT_HEADER_NAME}" PropertyType="String"/>'
                f'<t:ExtendedFieldURI DistinguishedPropertySetId="InternetHeaders" PropertyName="{BOT_MSG_ID_HEADER_NAME}" PropertyType="String"/>'
                "</t:AdditionalProperties>"
                "</m:ItemShape>"
                f"<m:ItemIds>{id_xml}</m:ItemIds>"
                "</m:GetItem>"
            )
            root, _ = self._soap_call(body, timeout=timeout)
            resp_msgs = root.findall(".//m:GetItemResponseMessage", NS_MAP)
            if not resp_msgs:
                raise EwsError("EWS GetItem response missing GetItemResponseMessage")
            for msg_el in resp_msgs:
                rclass = (msg_el.attrib.get("ResponseClass") or "").strip()
                if rclass != "Success":
                    rcode = _t_text(msg_el, "m:ResponseCode")
                    rtext = _t_text(msg_el, "m:MessageText") or rcode or "EWS GetItem failed"
                    if rcode == "ErrorItemNotFound":
                        continue
                    if rcode in _EWS_AUTH_CODES:
                        raise EwsAuthError(f"{rcode}: {rtext}", code=rcode)
                    raise EwsError(
                        f"{rcode}: {rtext}" if rcode else rtext,
                        code=rcode,
                        permanent=(rcode in _EWS_PERMANENT_CODES),
                    )
                items = msg_el.findall(".//m:Items/*", NS_MAP)
                if not items:
                    items = msg_el.findall(".//t:Items/*", NS_MAP)
                for item in items:
                    parsed = self._parse_ews_item(item, folder=folder, max_body_chars=max_body_chars)
                    if parsed is not None:
                        out.append(parsed)
        return out

    def _parse_ews_item(self, item: ET.Element, *, folder: str, max_body_chars: int) -> Optional[EwsEmailMessage]:
        iid_el = item.find("t:ItemId", NS_MAP)
        if iid_el is None:
            return None
        item_id = iid_el.attrib.get("Id", "").strip()
        if not item_id:
            return None
        change_key = iid_el.attrib.get("ChangeKey", "")

        subject = _t_text(item, "t:Subject") or "(No Subject)"
        from_name, from_addr = _extract_mailbox(item.find("t:From", NS_MAP))
        to_addrs = _extract_mailboxes(item.find("t:ToRecipients", NS_MAP))
        if not to_addrs:
            display_to = _t_text(item, "t:DisplayTo")
            if display_to:
                to_addrs = [entry.strip() for entry in display_to.split(";") if entry.strip()]
        cc_addrs = _extract_mailboxes(item.find("t:CcRecipients", NS_MAP))
        reply_to_list = _extract_mailboxes(item.find("t:ReplyTo", NS_MAP))
        reply_to_addr = reply_to_list[0] if reply_to_list else from_addr

        raw_date = _t_text(item, "t:DateTimeReceived") or _t_text(item, "t:DateTimeSent")
        dt = parse_ews_datetime(raw_date)
        occurred_at_ms = int(dt.timestamp() * 1000) if dt else int(datetime.now(timezone.utc).timestamp() * 1000)

        message_id = _t_text(item, "t:InternetMessageId")
        if message_id and not message_id.startswith("<"):
            message_id = f"<{message_id}>"
        in_reply_to = _t_text(item, "t:InReplyTo")
        if in_reply_to and not in_reply_to.startswith("<"):
            in_reply_to = f"<{in_reply_to}>"
        raw_refs = _t_text(item, "t:References")
        references = _MSG_ID_RE.findall(raw_refs) if raw_refs else []

        conv_el = item.find("t:ConversationId", NS_MAP)
        conversation_id = conv_el.attrib.get("Id", "").strip() if conv_el is not None else ""

        # Check custom bot headers both in InternetMessageHeaders and ExtendedProperty.
        is_bot_message = False
        bot_msg_id = ""
        for hdr in item.findall(".//t:InternetMessageHeader", NS_MAP):
            hname = (hdr.attrib.get("HeaderName") or "").strip().lower()
            hval = (hdr.text or "").strip()
            if hname == BOT_HEADER_NAME.lower() and hval:
                is_bot_message = True
            elif hname == BOT_MSG_ID_HEADER_NAME.lower() and hval:
                bot_msg_id = hval
                is_bot_message = True
        for ext in item.findall("t:ExtendedProperty", NS_MAP):
            furi = ext.find("t:ExtendedFieldURI", NS_MAP)
            if furi is None:
                continue
            pname = (furi.attrib.get("PropertyName") or "").strip().lower()
            pval = _t_text(ext, "t:Value")
            if pname == BOT_HEADER_NAME.lower() and pval:
                is_bot_message = True
            elif pname == BOT_MSG_ID_HEADER_NAME.lower() and pval:
                bot_msg_id = pval
                is_bot_message = True

        # Body extraction (Text requested; strip HTML cleanly if Exchange returned HTML).
        body_el = item.find("t:Body", NS_MAP)
        body_text = ""
        if body_el is not None and body_el.text:
            btype = (body_el.attrib.get("BodyType") or "Text").lower()
            body_text = _html_to_text(body_el.text) if btype == "html" else body_el.text.strip()
        if len(body_text) > max_body_chars:
            body_text = body_text[:max_body_chars].rstrip() + "\n... [truncated]"

        # Attachments (FileAttachment only; tag fetchRef with `ews:`).
        attachments: List[Dict[str, Any]] = []
        for att in item.findall(".//t:FileAttachment", NS_MAP):
            aid_el = att.find("t:AttachmentId", NS_MAP)
            aid = aid_el.attrib.get("Id", "").strip() if aid_el is not None else ""
            if not aid:
                continue
            fname = _t_text(att, "t:Name") or "attachment"
            ctype = (_t_text(att, "t:ContentType") or mimetypes.guess_type(fname)[0] or "application/octet-stream").lower()
            size_str = _t_text(att, "t:Size")
            try:
                size_bytes = int(size_str) if size_str else 0
            except ValueError:
                size_bytes = 0
            kind = "image" if ctype.startswith("image/") else ("audio" if ctype.startswith("audio/") else "file")
            attachments.append({
                "id": f"ews:{aid}",
                "kind": kind,
                "name": fname,
                "mimeType": ctype,
                "size": size_bytes,
                "sizeBytes": size_bytes,
                "fetchRef": f"ews:{aid}",
            })

        # Priority
        imp = _t_text(item, "t:Importance").lower()
        priority = "high" if imp == "high" else ("low" if imp == "low" else "normal")
        is_read = _t_text(item, "t:IsRead").lower() == "true"

        # Thread correlation matching IMAP format (`email:<root_message_id>`).
        if references:
            root_id = _strip_angle_brackets(references[0])
        elif in_reply_to:
            root_id = _strip_angle_brackets(in_reply_to)
        elif message_id:
            root_id = _strip_angle_brackets(message_id)
        elif conversation_id:
            root_id = f"ews:{hashlib.sha256(conversation_id.encode('utf-8')).hexdigest()[:24]}"
        else:
            root_id = f"ews:{hashlib.sha256(item_id.encode('utf-8')).hexdigest()[:24]}"

        thread_id = f"email:{root_id}"
        event_id = (
            message_id
            if (message_id and len(message_id) <= 256 and "\r" not in message_id and "\n" not in message_id)
            else f"email:ews:{hashlib.sha256(item_id.encode('utf-8')).hexdigest()[:24]}"
        )

        lines: List[str] = [f"Subject: {subject}"]
        if from_name and from_addr and from_name.lower() != from_addr.lower():
            lines.append(f"From: {from_name} <{from_addr}>")
        elif from_addr or from_name:
            lines.append(f"From: {from_addr or from_name}")
        if to_addrs:
            lines.append(f"To: {', '.join(to_addrs[:6])}")
        if cc_addrs:
            lines.append(f"Cc: {', '.join(cc_addrs[:6])}")
        if raw_date:
            lines.append(f"Date: {raw_date}")
        if body_text:
            lines.append("")
            lines.append(body_text)
        if attachments:
            att_desc = ", ".join(f"{a['name']} ({a['sizeBytes']}B)" for a in attachments[:8])
            lines.append("")
            lines.append(f"Attachments: {att_desc}")
        formatted_text = "\n".join(lines).strip()

        return EwsEmailMessage(
            item_id=item_id,
            change_key=change_key,
            folder=folder,
            message_id=message_id,
            in_reply_to=in_reply_to,
            references=references,
            conversation_id=conversation_id,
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
            body=body_text,
            formatted_text=formatted_text,
            attachments=attachments,
            priority=priority,
            is_bot_message=is_bot_message,
            bot_msg_id=bot_msg_id,
            is_read=is_read,
        )

    def mark_read(self, item_id: str, change_key: str = "", *, timeout: float = 10.0) -> None:
        ck_attr = f' ChangeKey="{sanitize_xml_attr(change_key)}"' if change_key else ""
        body = (
            '<m:UpdateItem ConflictResolution="AlwaysOverwrite" MessageDisposition="SaveOnly">'
            "<m:ItemChanges><t:ItemChange>"
            f'<t:ItemId Id="{sanitize_xml_attr(item_id)}"{ck_attr}/>'
            "<t:Updates><t:SetItemField>"
            '<t:FieldURI FieldURI="message:IsRead"/>'
            "<t:Message><t:IsRead>true</t:IsRead></t:Message>"
            "</t:SetItemField></t:Updates>"
            "</t:ItemChange></m:ItemChanges>"
            "</m:UpdateItem>"
        )
        root, _ = self._soap_call(body, timeout=timeout)
        msg_el = root.find(".//m:UpdateItemResponseMessage", NS_MAP)
        self._check_response_message(msg_el)

    def send_message(
        self,
        *,
        to_addrs: Sequence[str],
        cc_addrs: Sequence[str] = (),
        subject: str,
        body_text: str,
        in_reply_to: Optional[str] = None,
        references: Sequence[str] = (),
        bot_msg_id: str = "",
        timeout: float = 15.0,
    ) -> str:
        """Send an email via EWS CreateItem (<t:Message>) in strict types.xsd element order."""
        if not to_addrs:
            raise EwsError("At least one recipient is required", permanent=True)
        msg_uuid = bot_msg_id or f"<yi-ews-{uuid.uuid4().hex}@yi-console.local>"

        # Strict types.xsd order for t:Message:
        #   ItemType: Subject, Body, InReplyTo, ExtendedProperty...
        #   MessageType: ToRecipients, CcRecipients, References
        parts: List[str] = [
            f"<t:Subject>{sanitize_xml_text(subject)}</t:Subject>",
            f'<t:Body BodyType="Text">{sanitize_xml_text(body_text)}</t:Body>',
        ]
        if in_reply_to and in_reply_to.strip():
            parts.append(f"<t:InReplyTo>{sanitize_xml_text(in_reply_to.strip())}</t:InReplyTo>")

        parts.append(
            "<t:ExtendedProperty>"
            f'<t:ExtendedFieldURI DistinguishedPropertySetId="InternetHeaders" PropertyName="{BOT_HEADER_NAME}" PropertyType="String"/>'
            f"<t:Value>{BOT_HEADER_VALUE}</t:Value>"
            "</t:ExtendedProperty>"
        )
        parts.append(
            "<t:ExtendedProperty>"
            f'<t:ExtendedFieldURI DistinguishedPropertySetId="InternetHeaders" PropertyName="{BOT_MSG_ID_HEADER_NAME}" PropertyType="String"/>'
            f"<t:Value>{sanitize_xml_text(msg_uuid)}</t:Value>"
            "</t:ExtendedProperty>"
        )

        to_xml = "".join(
            f"<t:Mailbox><t:EmailAddress>{sanitize_xml_text(addr)}</t:EmailAddress></t:Mailbox>"
            for addr in to_addrs
        )
        parts.append(f"<t:ToRecipients>{to_xml}</t:ToRecipients>")

        if cc_addrs:
            cc_xml = "".join(
                f"<t:Mailbox><t:EmailAddress>{sanitize_xml_text(addr)}</t:EmailAddress></t:Mailbox>"
                for addr in cc_addrs
            )
            parts.append(f"<t:CcRecipients>{cc_xml}</t:CcRecipients>")

        if references:
            ref_str = " ".join(r.strip() for r in references if str(r).strip())
            if ref_str:
                parts.append(f"<t:References>{sanitize_xml_text(ref_str)}</t:References>")

        body = (
            '<m:CreateItem MessageDisposition="SendAndSaveCopy">'
            f"<m:Items><t:Message>{''.join(parts)}</t:Message></m:Items>"
            "</m:CreateItem>"
        )
        root, _ = self._soap_call(body, timeout=timeout)
        msg_el = root.find(".//m:CreateItemResponseMessage", NS_MAP)
        self._check_response_message(msg_el)
        return msg_uuid

    def search_messages(
        self,
        *,
        query: str = "",
        sender: str = "",
        subject: str = "",
        unseen: bool = False,
        since: str = "",
        folder: str = "INBOX",
        limit: int = 20,
        timeout: float = 15.0,
    ) -> Dict[str, Any]:
        """Search emails via EWS FindItem (AQS QueryString with automatic Restriction fallback)."""
        resolved = self.resolve_folder_id(folder, timeout=timeout)
        cap = max(1, min(50, int(limit)))

        # Build AQS QueryString (cannot be combined with Restriction in EWS!).
        aqs_terms: List[str] = []
        if sender:
            aqs_terms.append(f'from:"{_sanitize_aqs_term(sender)}"')
        if subject:
            aqs_terms.append(f'subject:"{_sanitize_aqs_term(subject)}"')
        if unseen:
            aqs_terms.append("isread:false")
        if since:
            since_dt = parse_ews_datetime(since) or parse_ews_datetime(f"{since}T00:00:00Z")
            if since_dt is not None:
                aqs_terms.append(f"received:>={since_dt.strftime('%Y-%m-%d')}")
        if query:
            aqs_terms.append(_sanitize_aqs_term(query))

        # Note: Real Exchange FindItem rejects collection properties like message:ToRecipients
        # with ErrorInvalidPropertyRequest; request item:DisplayTo instead.
        item_shape = (
            "<m:ItemShape>"
            "<t:BaseShape>IdOnly</t:BaseShape>"
            "<t:AdditionalProperties>"
            '<t:FieldURI FieldURI="item:Subject"/>'
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            '<t:FieldURI FieldURI="item:ConversationId"/>'
            '<t:FieldURI FieldURI="item:DisplayTo"/>'
            '<t:FieldURI FieldURI="message:From"/>'
            '<t:FieldURI FieldURI="message:InternetMessageId"/>'
            '<t:FieldURI FieldURI="message:IsRead"/>'
            "</t:AdditionalProperties>"
            "</m:ItemShape>"
        )
        folder_xml = f"<m:ParentFolderIds>{_folder_id_xml(folder, resolved_id=resolved)}</m:ParentFolderIds>"
        sort_xml = (
            "<m:SortOrder>"
            '<t:FieldOrder Order="Descending">'
            '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
            "</t:FieldOrder>"
            "</m:SortOrder>"
        )

        use_fallback = False
        root: Optional[ET.Element] = None
        if aqs_terms:
            aqs_str = " ".join(aqs_terms)
            body_aqs = (
                '<m:FindItem Traversal="Shallow">'
                f"{item_shape}"
                f'<m:IndexedPageItemView MaxEntriesReturned="{cap}" Offset="0" BasePoint="Beginning"/>'
                f"{sort_xml}"
                f"{folder_xml}"
                f"<m:QueryString>{sanitize_xml_text(aqs_str)}</m:QueryString>"
                "</m:FindItem>"
            )
            try:
                root, _ = self._soap_call(body_aqs, timeout=timeout)
                msg_el = root.find(".//m:FindItemResponseMessage", NS_MAP)
                self._check_response_message(msg_el)
            except EwsError as exc:
                if exc.code in (
                    "ErrorSearchFolderNotInitialized",
                    "ErrorUnsupportedQueryFilter",
                    "ErrorInvalidOperation",
                    "ErrorContentIndexingNotEnabled",
                    "ErrorUnsupportedPathForSortGroup",
                    "ErrorSearchTimeoutExpired",
                ):
                    use_fallback = True
                    root = None
                else:
                    raise

        if root is None:
            # Restriction + client-side filter fallback (also used when no search filters given).
            restrictions: List[str] = []
            if unseen:
                restrictions.append(
                    "<t:IsEqualTo>"
                    '<t:FieldURI FieldURI="message:IsRead"/>'
                    '<t:FieldURIOrConstant><t:Constant Value="false"/></t:FieldURIOrConstant>'
                    "</t:IsEqualTo>"
                )
            if since:
                since_dt = parse_ews_datetime(since) or parse_ews_datetime(f"{since}T00:00:00Z")
                if since_dt is not None:
                    restrictions.append(
                        "<t:IsGreaterThanOrEqualTo>"
                        '<t:FieldURI FieldURI="item:DateTimeReceived"/>'
                        f'<t:FieldURIOrConstant><t:Constant Value="{sanitize_xml_attr(format_ews_datetime(since_dt))}"/></t:FieldURIOrConstant>'
                        "</t:IsGreaterThanOrEqualTo>"
                    )
            if subject:
                restrictions.append(
                    '<t:Contains ContainmentMode="Substring" ContainmentComparison="IgnoreCase">'
                    '<t:FieldURI FieldURI="item:Subject"/>'
                    f'<t:Constant Value="{sanitize_xml_attr(subject)}"/>'
                    "</t:Contains>"
                )

            restr_xml = ""
            if len(restrictions) == 1:
                restr_xml = f"<m:Restriction>{restrictions[0]}</m:Restriction>"
            elif len(restrictions) > 1:
                restr_xml = f"<m:Restriction><t:And>{''.join(restrictions)}</t:And></m:Restriction>"

            scan_cap = max(cap, 100) if (use_fallback and (sender or query)) else cap
            body_restr = (
                '<m:FindItem Traversal="Shallow">'
                f"{item_shape}"
                f'<m:IndexedPageItemView MaxEntriesReturned="{scan_cap}" Offset="0" BasePoint="Beginning"/>'
                f"{restr_xml}"
                f"{sort_xml}"
                f"{folder_xml}"
                "</m:FindItem>"
            )
            root, _ = self._soap_call(body_restr, timeout=timeout)
            msg_el = root.find(".//m:FindItemResponseMessage", NS_MAP)
            self._check_response_message(msg_el)

        assert root is not None
        msg_el = root.find(".//m:FindItemResponseMessage", NS_MAP)
        assert msg_el is not None
        rf = msg_el.find("m:RootFolder", NS_MAP)
        total_in_view = int(rf.attrib.get("TotalItemsInView", "0")) if rf is not None else 0

        results: List[Dict[str, Any]] = []
        sender_lc = sender.lower()
        query_lc = query.lower()
        for item in msg_el.findall(".//t:Items/*", NS_MAP):
            parsed = self._parse_ews_item(item, folder=folder, max_body_chars=2000)
            if parsed is None:
                continue
            if use_fallback:
                if sender_lc and sender_lc not in f"{parsed.from_name} {parsed.from_addr}".lower():
                    continue
                if query_lc and query_lc not in f"{parsed.subject} {parsed.from_name} {parsed.from_addr}".lower():
                    continue
            results.append({
                "itemId": parsed.item_id,
                "folder": folder,
                "messageId": parsed.message_id,
                "threadId": parsed.thread_id,
                "from": parsed.from_addr,
                "fromName": parsed.from_name,
                "to": parsed.to_addrs,
                "subject": parsed.subject,
                "date": parsed.raw_date,
                "occurredAt": parsed.occurred_at_ms,
            })
            if len(results) >= cap:
                break

        return {
            "folder": folder,
            "totalMatched": len(results) if use_fallback else max(total_in_view, len(results)),
            "messages": results,
        }

    def get_attachment(
        self,
        attachment_id: str,
        *,
        max_bytes: int,
        timeout: float = 20.0,
    ) -> Dict[str, Any]:
        """Download a single EWS FileAttachment enforcing strict raw and HTTP size caps."""
        clean_id = str(attachment_id or "").strip()
        if not clean_id:
            raise EwsError("Attachment ID is required", permanent=True)
        # Base64 expands by ~4/3 plus SOAP envelope overhead.
        http_cap = int(max_bytes * 1.45) + 65536
        body = (
            "<m:GetAttachment>"
            "<m:AttachmentIds>"
            f'<t:AttachmentId Id="{sanitize_xml_attr(clean_id)}"/>'
            "</m:AttachmentIds>"
            "</m:GetAttachment>"
        )
        root, _ = self._soap_call(body, timeout=timeout, max_bytes=http_cap)
        msg_el = root.find(".//m:GetAttachmentResponseMessage", NS_MAP)
        self._check_response_message(msg_el)
        assert msg_el is not None
        att = msg_el.find(".//t:FileAttachment", NS_MAP)
        if att is None:
            raise EwsError(f"Attachment {clean_id!r} not found", permanent=True)
        raw_b64 = _t_text(att, "t:Content")
        try:
            payload = base64.b64decode(raw_b64, validate=False) if raw_b64 else b""
        except Exception as exc:
            raise EwsError(f"Failed to decode attachment content: {exc}") from exc
        if len(payload) > max_bytes:
            raise EwsError(f"Attachment size ({len(payload)} bytes) exceeds limit ({max_bytes} bytes)", permanent=True)
        fname = _t_text(att, "t:Name") or "attachment"
        fname = fname.replace("/", "_").replace("\\", "_").replace("\r", "").replace("\n", "").replace("\x00", "").strip() or "attachment"
        mime_type = (_t_text(att, "t:ContentType") or mimetypes.guess_type(fname)[0] or "application/octet-stream").lower()
        return {
            "dataBase64": base64.b64encode(payload).decode("ascii"),
            "mimeType": mime_type,
            "fileName": fname,
            "name": fname,
            "size": len(payload),
            "sizeBytes": len(payload),
        }

    def get_thread_messages(
        self,
        *,
        cached_item_ids: Sequence[str],
        channel_id: str = "",
        folder: str = "INBOX",
        limit: int = 20,
        cursor_offset: int = 0,
        max_body_chars: int = 16000,
        timeout: float = 15.0,
    ) -> Dict[str, Any]:
        """Fetch conversation context from cached EWS item IDs (falling back to sender search)."""
        ids = [str(i).strip() for i in cached_item_ids if str(i).strip()]
        if not ids and channel_id:
            sr = self.search_messages(sender=channel_id, folder=folder, limit=min(50, limit + cursor_offset), timeout=timeout)
            ids = [m["itemId"] for m in reversed(sr.get("messages") or []) if m.get("itemId")]

        total = len(ids)
        end = max(0, total - cursor_offset) if cursor_offset > 0 else total
        start = max(0, end - limit)
        page_ids = ids[start:end]
        next_cursor = str(total - start) if start > 0 else None

        fetched = self.get_items(page_ids, folder=folder, max_body_chars=max_body_chars, timeout=timeout)
        fetched.sort(key=lambda m: m.occurred_at_ms)
        messages = [
            {
                "id": m.event_id,
                "sender": {
                    "id": m.from_addr or "unknown",
                    "name": m.from_name or m.from_addr or "unknown",
                    "role": "bot" if m.is_bot_message else "user",
                },
                "occurredAt": m.occurred_at_ms,
                "text": m.formatted_text,
                "attachments": m.attachments,
            }
            for m in fetched
        ]
        return {"messages": messages, "nextCursor": next_cursor}
