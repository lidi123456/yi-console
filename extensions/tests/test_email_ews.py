#!/usr/bin/env python3
"""Comprehensive unit and local mock Exchange EWS + NTLMv2 + Auto-Discovery E2E test suite."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import hmac
import http.server
import importlib.util
import json
import os
import re
import socketserver
import struct
import subprocess
import sys
import threading
import time
import unittest
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[1]
EMAIL_DIR = ROOT / "connectors" / "email"
SDK_DIR = ROOT / "sdks" / "python"
for p in (str(EMAIL_DIR), str(SDK_DIR)):
    if p not in sys.path:
        sys.path.insert(0, p)

import autodiscover  # noqa: E402
import ews  # noqa: E402
import ntlm  # noqa: E402
from yi_connector import OutboxError  # noqa: E402


def _load_email_module():
    if "email_connector_main" in sys.modules:
        return sys.modules["email_connector_main"]
    spec = importlib.util.spec_from_file_location("email_connector_main", EMAIL_DIR / "main.py")
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules["email_connector_main"] = mod
    spec.loader.exec_module(mod)
    return mod


email_mod = _load_email_module()

SOAP_NS = ews.SOAP_NS
M_NS = ews.M_NS
T_NS = ews.T_NS
NS_MAP = ews.NS_MAP


# ---------- Minimal ASN.1 DER Synthetic Cert Helper (RFC 5929 Unit Test) ----------


def _der_tlv(tag: int, content: bytes) -> bytes:
    n = len(content)
    if n < 0x80:
        length = bytes([n])
    elif n < 0x100:
        length = bytes([0x81, n])
    else:
        length = bytes([0x82, (n >> 8) & 0xFF, n & 0xFF])
    return bytes([tag]) + length + content


def _der_oid(oid_str: str) -> bytes:
    parts = [int(p) for p in oid_str.split(".")]
    out = bytearray([parts[0] * 40 + parts[1]])
    for v in parts[2:]:
        if v == 0:
            out.append(0)
            continue
        segs = []
        while v:
            segs.append(v & 0x7F)
            v >>= 7
        segs.reverse()
        for idx, s in enumerate(segs):
            out.append(s | (0x80 if idx < len(segs) - 1 else 0))
    return _der_tlv(0x06, bytes(out))


def _build_synthetic_cert_der(sig_oid: str, *, pss_hash_oid: Optional[str] = None) -> bytes:
    tbs = _der_tlv(0x30, b"\x02\x01\x01")
    if pss_hash_oid:
        hash_alg = _der_tlv(0x30, _der_oid(pss_hash_oid))
        ctx0 = _der_tlv(0xA0, hash_alg)
        params = _der_tlv(0x30, ctx0)
        sig_alg = _der_tlv(0x30, _der_oid(sig_oid) + params)
    else:
        sig_alg = _der_tlv(0x30, _der_oid(sig_oid) + b"\x05\x00")
    sig_val = _der_tlv(0x03, b"\x00\xde\xad\xbe\xef")
    return _der_tlv(0x30, tbs + sig_alg + sig_val)


# ---------- NTLM Server-Side Cryptographic Verifier Helper ----------


def _build_mock_type2(
    server_challenge: bytes,
    *,
    nb_domain: str = "CORP",
    nb_computer: str = "EXCH01",
    dns_domain: str = "corp.example.com",
    dns_computer: str = "exch01.corp.example.com",
    timestamp_bytes: Optional[bytes] = None,
) -> bytes:
    ts = timestamp_bytes or struct.pack("<Q", 134100000000000000)
    av_pairs = [
        (ntlm.AV_NB_DOMAIN_NAME, nb_domain.encode("utf-16-le")),
        (ntlm.AV_NB_COMPUTER_NAME, nb_computer.encode("utf-16-le")),
        (ntlm.AV_DNS_DOMAIN_NAME, dns_domain.encode("utf-16-le")),
        (ntlm.AV_DNS_COMPUTER_NAME, dns_computer.encode("utf-16-le")),
        (ntlm.AV_TIMESTAMP, ts),
    ]
    target_info = ntlm.encode_av_pairs(av_pairs)
    target_name = nb_domain.encode("utf-16-le")
    flags = (
        ntlm.NTLMSSP_NEGOTIATE_UNICODE
        | ntlm.NTLMSSP_NEGOTIATE_NTLM
        | ntlm.NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY
        | ntlm.NTLMSSP_NEGOTIATE_TARGET_INFO
        | ntlm.NTLMSSP_NEGOTIATE_VERSION
        | ntlm.NTLMSSP_NEGOTIATE_128
        | ntlm.NTLMSSP_NEGOTIATE_56
    )
    tname_off = 56
    ti_off = tname_off + len(target_name)
    header = (
        ntlm.NTLMSSP_SIGNATURE
        + struct.pack("<I", 2)
        + struct.pack("<HHI", len(target_name), len(target_name), tname_off)
        + struct.pack("<I", flags)
        + server_challenge
        + (b"\x00" * 8)
        + struct.pack("<HHI", len(target_info), len(target_info), ti_off)
        + ntlm.NTLMSSP_VERSION_BYTES
    )
    return header + target_name + target_info


def _verify_type3_ntlmv2(
    type1_raw: bytes,
    type2_raw: bytes,
    type3_raw: bytes,
    *,
    accepted_users: Dict[str, str],
    expected_spn_host: Optional[str] = None,
    expected_cb_hash: Optional[bytes] = None,
) -> Tuple[bool, str, Dict[str, Any]]:
    """Independently verify client NTLMv2 Type 3 NTProofStr, LMv2 zeros, AV_PAIRs, and 16-byte MIC."""
    if len(type3_raw) < 88 or type3_raw[:8] != ntlm.NTLMSSP_SIGNATURE:
        return False, "invalid type3 header", {}
    if struct.unpack_from("<I", type3_raw, 8)[0] != 3:
        return False, "not type3", {}
    lm_len, _, lm_off = struct.unpack_from("<HHI", type3_raw, 12)
    nt_len, _, nt_off = struct.unpack_from("<HHI", type3_raw, 20)
    dom_len, _, dom_off = struct.unpack_from("<HHI", type3_raw, 28)
    user_len, _, user_off = struct.unpack_from("<HHI", type3_raw, 36)
    neg_flags = struct.unpack_from("<I", type3_raw, 60)[0]
    mic = type3_raw[72:88]

    lm_resp = type3_raw[lm_off : lm_off + lm_len]
    nt_resp = type3_raw[nt_off : nt_off + nt_len]
    dom = type3_raw[dom_off : dom_off + dom_len].decode("utf-16-le")
    user = type3_raw[user_off : user_off + user_len].decode("utf-16-le")

    full_identity = f"{dom}\\{user}" if dom else user
    password = accepted_users.get(full_identity)
    if password is None:
        return False, f"unknown user {full_identity!r}", {"user": full_identity}

    if len(nt_resp) < 16 + 28:
        return False, "short nt_response", {"user": full_identity}
    nt_proof = nt_resp[:16]
    temp = nt_resp[16:]
    server_challenge = type2_raw[24:32]

    # Check AV_PAIRs inside temp (after 28-byte fixed NTLMv2 client challenge header).
    av_raw = temp[28:-4]
    av_pairs = dict(ntlm.parse_av_pairs(av_raw))
    if ntlm.AV_FLAGS not in av_pairs:
        return False, "missing MsvAvFlags", {"user": full_identity}
    av_flags_val = struct.unpack("<I", av_pairs[ntlm.AV_FLAGS])[0]
    if not (av_flags_val & ntlm.AV_FLAG_MIC_PRESENT):
        return False, "MsvAvFlags MIC bit not set", {"user": full_identity}
    if expected_spn_host is not None:
        got_spn = av_pairs.get(ntlm.AV_TARGET_NAME, b"").decode("utf-16-le", errors="replace")
        if got_spn.lower() != f"http/{expected_spn_host}".lower():
            return False, f"SPN mismatch: {got_spn!r}", {"user": full_identity}
    if expected_cb_hash is not None:
        if av_pairs.get(ntlm.AV_CHANNEL_BINDINGS) != expected_cb_hash:
            return False, "channel binding hash mismatch", {"user": full_identity}

    # Verify LMv2 is 24 zero bytes when Type 2 had MsvAvTimestamp.
    if lm_resp != (b"\x00" * 24):
        return False, "expected 24-zero LMv2 when server timestamp present", {"user": full_identity}

    # Verify NTProofStr & SessionBaseKey & 16-byte MIC.
    nt_hash = ntlm.md4_digest(password.encode("utf-16-le"))
    resp_key_nt = hmac.new(nt_hash, (user.upper() + dom).encode("utf-16-le"), hashlib.md5).digest()
    expected_proof = hmac.new(resp_key_nt, server_challenge + temp, hashlib.md5).digest()
    if not hmac.compare_digest(nt_proof, expected_proof):
        return False, "NTProofStr mismatch", {"user": full_identity}

    session_base_key = hmac.new(resp_key_nt, nt_proof, hashlib.md5).digest()
    type3_zero_mic = type3_raw[:72] + (b"\x00" * 16) + type3_raw[88:]
    expected_mic = hmac.new(session_base_key, type1_raw + type2_raw + type3_zero_mic, hashlib.md5).digest()
    if not hmac.compare_digest(mic, expected_mic):
        return False, "MIC verification failed", {"user": full_identity}

    return True, "ok", {
        "user": full_identity,
        "flags": neg_flags,
        "av_pairs": av_pairs,
        "mic": mic,
    }


# ---------- In-Process Loopback Mock Exchange EWS HTTP/1.1 Server ----------


@dataclass
class MockEwsMessage:
    item_id: str
    change_key: str = "CK-1"
    folder: str = "inbox"
    subject: str = "Test Subject"
    body: str = "Hello from Exchange"
    body_type: str = "Text"
    from_name: str = "Alice"
    from_addr: str = "alice@corp.example.com"
    to_addrs: List[str] = field(default_factory=lambda: ["bot@corp.example.com"])
    cc_addrs: List[str] = field(default_factory=list)
    received_at: str = "2026-12-22T02:00:00Z"
    message_id: str = "<ews-1@corp.example.com>"
    in_reply_to: str = ""
    references: str = ""
    conversation_id: str = "CONV-1"
    importance: str = "Normal"
    is_read: bool = False
    headers: Dict[str, str] = field(default_factory=dict)
    attachments: List[Dict[str, Any]] = field(default_factory=list)


class MockExchangeServer:
    """HTTP/1.1 keep-alive Exchange EWS + Autodiscover mock server with real NTLMv2 + Basic auth."""

    def __init__(
        self,
        *,
        accepted_users: Optional[Dict[str, str]] = None,
        allow_ntlm: bool = True,
        allow_basic: bool = True,
        nb_domain: str = "CORP",
        dns_domain: str = "corp.example.com",
    ) -> None:
        self.accepted_users: Dict[str, str] = dict(
            accepted_users
            or {
                "bot@corp.example.com": "CorpPass!2026",
                "CORP\\bot": "CorpPass!2026",
            }
        )
        self.allow_ntlm = allow_ntlm
        self.allow_basic = allow_basic
        self.nb_domain = nb_domain
        self.dns_domain = dns_domain
        self.lock = threading.Lock()
        self.messages: List[MockEwsMessage] = []
        self.attachments_by_id: Dict[str, Dict[str, Any]] = {}
        self.sent_create_items: List[Dict[str, Any]] = []
        self.soap_ops: List[str] = []
        self.failed_auth_attempts: int = 0
        self.total_requests: int = 0
        self.reject_aqs: bool = False
        self.aqs_reject_code: str = "ErrorUnsupportedQueryFilter"
        self.get_item_error_code: Optional[str] = None
        self.soap_fault_code: Optional[str] = None
        self.forced_http_status: Optional[int] = None
        self.forced_http_headers: Dict[str, str] = {}
        self.find_item_display_to_only: bool = False
        self.inject_ntlm_401_count: int = 0
        self.type2_set_cookie: Optional[str] = None
        self.type2_set_cookies: List[str] = []
        self.resp_set_cookies: List[str] = []
        self.auth_delay_sec: float = 0.0
        self.seen_cookies: List[str] = []
        self.last_aqs_query: str = ""
        self.return_xxe: bool = False
        self.oversized_body_size: int = 0
        self.custom_folders: Dict[str, str] = {
            "F-INBOX": "Inbox-Localized",
            "F-CUSTOM-1": "Project Alerts",
        }
        self.folder_parents: Dict[str, str] = {}
        self.non_mail_folders: List[Tuple[str, str, str]] = []  # (tag_name, fid, display_name)
        self.find_folder_page_size: int = 200
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.port: int = 0

    @property
    def ews_url(self) -> str:
        return f"http://127.0.0.1:{self.port}/EWS/Exchange.asmx"

    def add_message(self, msg: MockEwsMessage) -> None:
        with self.lock:
            self.messages.append(msg)
            for att in msg.attachments:
                self.attachments_by_id[att["id"]] = att

    def start(self) -> None:
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _send_bytes(self, status: int, body: bytes, headers: Optional[Dict[str, str]] = None) -> None:
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Date", "Tue, 22 Dec 2026 02:30:00 GMT")
                self.send_header("Connection", "keep-alive")
                for k, v in (headers or {}).items():
                    self.send_header(k, v)
                for ck in list(parent.resp_set_cookies):
                    self.send_header("Set-Cookie", ck)
                self.end_headers()
                if body:
                    self.wfile.write(body)
                self.wfile.flush()

            def _send_401(self, challenge_b64: Optional[str] = None) -> None:
                self.send_response(401)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "keep-alive")
                if challenge_b64:
                    self.send_header("WWW-Authenticate", f"NTLM {challenge_b64}")
                    if parent.type2_set_cookie:
                        self.send_header("Set-Cookie", parent.type2_set_cookie)
                    for ck in list(parent.type2_set_cookies):
                        self.send_header("Set-Cookie", ck)
                else:
                    if parent.allow_ntlm:
                        self.send_header("WWW-Authenticate", "Negotiate")
                        self.send_header("WWW-Authenticate", "NTLM")
                    if parent.allow_basic:
                        self.send_header("WWW-Authenticate", 'Basic realm="Exchange"')
                self.end_headers()
                self.wfile.flush()

            def _authenticate(self) -> Optional[str]:
                delay = parent.auth_delay_sec
                if delay > 0:
                    time.sleep(delay)
                with parent.lock:
                    parent.total_requests += 1
                    cookie_hdr = self.headers.get("Cookie")
                    if cookie_hdr:
                        parent.seen_cookies.append(cookie_hdr)
                auth_hdr = self.headers.get("Authorization") or ""
                if getattr(self, "_ntlm_authed_user", None) and not auth_hdr:
                    with parent.lock:
                        if parent.inject_ntlm_401_count > 0:
                            # Simulate keep-alive context drop so client falls through to fresh NTLM handshake
                            self._ntlm_authed_user = None  # type: ignore[attr-defined]
                            self._send_401()
                            return None
                    return self._ntlm_authed_user  # type: ignore[attr-defined]

                if not auth_hdr:
                    self._send_401()
                    return None

                if auth_hdr.startswith("Basic "):
                    if not parent.allow_basic:
                        with parent.lock:
                            parent.failed_auth_attempts += 1
                        self._send_401()
                        return None
                    try:
                        decoded = base64.b64decode(auth_hdr[6:].strip()).decode("utf-8")
                        user, pwd = decoded.split(":", 1)
                    except Exception:
                        with parent.lock:
                            parent.failed_auth_attempts += 1
                        self._send_401()
                        return None
                    with parent.lock:
                        ok = parent.accepted_users.get(user) == pwd
                        if not ok:
                            parent.failed_auth_attempts += 1
                    if not ok:
                        self._send_401()
                        return None
                    return user

                if auth_hdr.startswith("NTLM "):
                    if not parent.allow_ntlm:
                        self._send_401()
                        return None
                    token = base64.b64decode(auth_hdr[5:].strip())
                    if len(token) < 12 or token[:8] != ntlm.NTLMSSP_SIGNATURE:
                        self._send_401()
                        return None
                    mtype = struct.unpack_from("<I", token, 8)[0]
                    if mtype == 1:
                        chal = b"\x11\x22\x33\x44\x55\x66\x77\x88"
                        t2 = _build_mock_type2(
                            chal,
                            nb_domain=parent.nb_domain,
                            dns_domain=parent.dns_domain,
                        )
                        self._ntlm_t1 = token  # type: ignore[attr-defined]
                        self._ntlm_t2 = t2  # type: ignore[attr-defined]
                        self._send_401(base64.b64encode(t2).decode("ascii"))
                        return None
                    if mtype == 3:
                        with parent.lock:
                            if parent.inject_ntlm_401_count > 0:
                                parent.inject_ntlm_401_count -= 1
                                parent.failed_auth_attempts += 1
                                self._send_401()
                                return None
                        t1 = getattr(self, "_ntlm_t1", b"")
                        t2 = getattr(self, "_ntlm_t2", b"")
                        with parent.lock:
                            users_copy = dict(parent.accepted_users)
                        ok, _reason, info = _verify_type3_ntlmv2(
                            t1,
                            t2,
                            token,
                            accepted_users=users_copy,
                            expected_spn_host="127.0.0.1",
                        )
                        if not ok:
                            with parent.lock:
                                parent.failed_auth_attempts += 1
                            self._send_401()
                            return None
                        self._ntlm_authed_user = info["user"]  # type: ignore[attr-defined]
                        return info["user"]

                self._send_401()
                return None

            def do_GET(self) -> None:
                clen = int(self.headers.get("Content-Length") or "0")
                if clen > 0:
                    self.rfile.read(clen)
                user = self._authenticate()
                if user is None:
                    return
                self._send_bytes(200, b"OK", {"Content-Type": "text/plain"})

            def do_POST(self) -> None:
                clen = int(self.headers.get("Content-Length") or "0")
                body = self.rfile.read(clen) if clen > 0 else b""
                user = self._authenticate()
                if user is None:
                    return
                if parent.return_xxe:
                    xxe = b'<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><foo>&xxe;</foo>'
                    self._send_bytes(200, xxe, {"Content-Type": "text/xml; charset=utf-8"})
                    return
                if parent.oversized_body_size > 0:
                    self._send_bytes(200, b"A" * parent.oversized_body_size, {"Content-Type": "text/xml; charset=utf-8"})
                    return
                if parent.forced_http_status is not None:
                    hdrs = {"Content-Type": "text/plain"}
                    hdrs.update(parent.forced_http_headers)
                    self._send_bytes(parent.forced_http_status, b"rate limited or bad request", hdrs)
                    return
                if parent.soap_fault_code:
                    fc = ews.sanitize_xml_text(parent.soap_fault_code)
                    fault_xml = self._wrap_soap(
                        "<s:Fault>"
                        f"<faultcode>a:{fc}</faultcode>"
                        "<faultstring>Access denied or mailbox unavailable.</faultstring>"
                        '<detail xmlns:e="http://schemas.microsoft.com/exchange/services/2006/errors">'
                        f"<e:ResponseCode>{fc}</e:ResponseCode>"
                        f"<e:Message>Forced SOAP fault {fc}</e:Message>"
                        "</detail>"
                        "</s:Fault>"
                    )
                    self._send_bytes(500, fault_xml.encode("utf-8"), {"Content-Type": "text/xml; charset=utf-8"})
                    return
                status, resp_xml = self._handle_soap(body)
                self._send_bytes(status, resp_xml.encode("utf-8"), {"Content-Type": "text/xml; charset=utf-8"})

            def _wrap_soap(self, inner: str) -> str:
                return (
                    '<?xml version="1.0" encoding="utf-8"?>'
                    f'<s:Envelope xmlns:s="{SOAP_NS}" xmlns:m="{M_NS}" xmlns:t="{T_NS}">'
                    f"<s:Body>{inner}</s:Body></s:Envelope>"
                )

            def _render_msg_xml(
                self,
                m: MockEwsMessage,
                *,
                include_body: bool = True,
                display_to_only: bool = False,
            ) -> str:
                to_xml = "".join(
                    f"<t:Mailbox><t:EmailAddress>{ews.sanitize_xml_text(a)}</t:EmailAddress></t:Mailbox>"
                    for a in m.to_addrs
                )
                display_to_xml = (
                    f"<t:DisplayTo>{ews.sanitize_xml_text('; '.join(m.to_addrs))}</t:DisplayTo>"
                    if m.to_addrs
                    else ""
                )
                cc_xml = "".join(
                    f"<t:Mailbox><t:EmailAddress>{ews.sanitize_xml_text(a)}</t:EmailAddress></t:Mailbox>"
                    for a in m.cc_addrs
                )
                hdr_xml = "".join(
                    f'<t:InternetMessageHeader HeaderName="{ews.sanitize_xml_attr(k)}">{ews.sanitize_xml_text(v)}</t:InternetMessageHeader>'
                    for k, v in m.headers.items()
                )
                att_xml = ""
                if m.attachments:
                    att_items = "".join(
                        "<t:FileAttachment>"
                        f'<t:AttachmentId Id="{ews.sanitize_xml_attr(a["id"])}"/>'
                        f"<t:Name>{ews.sanitize_xml_text(a['name'])}</t:Name>"
                        f"<t:ContentType>{ews.sanitize_xml_text(a['mimeType'])}</t:ContentType>"
                        f"<t:Size>{len(a['data'])}</t:Size>"
                        "</t:FileAttachment>"
                        for a in m.attachments
                    )
                    att_xml = f"<t:Attachments>{att_items}</t:Attachments>"
                body_part = (
                    f'<t:Body BodyType="{ews.sanitize_xml_attr(m.body_type)}">{ews.sanitize_xml_text(m.body)}</t:Body>'
                    if include_body
                    else ""
                )
                return (
                    "<t:Message>"
                    f'<t:ItemId Id="{ews.sanitize_xml_attr(m.item_id)}" ChangeKey="{ews.sanitize_xml_attr(m.change_key)}"/>'
                    f"<t:Subject>{ews.sanitize_xml_text(m.subject)}</t:Subject>"
                    f"{body_part}"
                    f"<t:DateTimeReceived>{ews.sanitize_xml_text(m.received_at)}</t:DateTimeReceived>"
                    f"<t:Importance>{ews.sanitize_xml_text(m.importance)}</t:Importance>"
                    f'<t:ConversationId Id="{ews.sanitize_xml_attr(m.conversation_id)}"/>'
                    f"{att_xml}"
                    f"<t:InternetMessageHeaders>{hdr_xml}</t:InternetMessageHeaders>"
                    "<t:From><t:Mailbox>"
                    f"<t:Name>{ews.sanitize_xml_text(m.from_name)}</t:Name>"
                    f"<t:EmailAddress>{ews.sanitize_xml_text(m.from_addr)}</t:EmailAddress>"
                    "</t:Mailbox></t:From>"
                    + (display_to_xml if display_to_only else f"<t:ToRecipients>{to_xml}</t:ToRecipients>")
                    + (f"<t:CcRecipients>{cc_xml}</t:CcRecipients>" if cc_xml else "")
                    + f"<t:InternetMessageId>{ews.sanitize_xml_text(m.message_id)}</t:InternetMessageId>"
                    + (f"<t:InReplyTo>{ews.sanitize_xml_text(m.in_reply_to)}</t:InReplyTo>" if m.in_reply_to else "")
                    + (f"<t:References>{ews.sanitize_xml_text(m.references)}</t:References>" if m.references else "")
                    + f"<t:IsRead>{'true' if m.is_read else 'false'}</t:IsRead>"
                    + "</t:Message>"
                )

            def _handle_soap(self, raw_body: bytes) -> Tuple[int, str]:
                root = ET.fromstring(raw_body)
                body_el = root.find("s:Body", NS_MAP)
                assert body_el is not None
                op_el = list(body_el)[0]
                op = op_el.tag.rsplit("}", 1)[-1]
                with parent.lock:
                    parent.soap_ops.append(op)

                # Mirror real Exchange types.xsd UnindexedFieldURIType schema validation!
                valid_field_uris = {
                    "folder:ParentFolderId",
                    "item:Attachments",
                    "item:Body",
                    "item:ConversationId",
                    "item:DateTimeReceived",
                    "item:DateTimeSent",
                    "item:DisplayTo",
                    "item:Importance",
                    "item:InReplyTo",
                    "item:InternetMessageHeaders",
                    "item:ItemClass",
                    "item:Subject",
                    "message:CcRecipients",
                    "message:From",
                    "message:InternetMessageId",
                    "message:IsRead",
                    "message:References",
                    "message:ReplyTo",
                    "message:ToRecipients",
                }
                for furi in op_el.findall(".//t:FieldURI", NS_MAP):
                    fname = furi.attrib.get("FieldURI", "")
                    if fname not in valid_field_uris:
                        fault_xml = self._wrap_soap(
                            "<s:Fault>"
                            "<faultcode>a:ErrorSchemaValidation</faultcode>"
                            "<faultstring>The request is invalid.</faultstring>"
                            '<detail xmlns:e="http://schemas.microsoft.com/exchange/services/2006/errors">'
                            "<e:ResponseCode>ErrorSchemaValidation</e:ResponseCode>"
                            "<e:Message>The request failed schema validation.</e:Message>"
                            "<t:MessageXml>"
                            "<t:LineNumber>1</t:LineNumber>"
                            "<t:LinePosition>120</t:LinePosition>"
                            f"<t:Violation>Invalid FieldURI {ews.sanitize_xml_text(fname)}</t:Violation>"
                            "</t:MessageXml>"
                            "</detail>"
                            "</s:Fault>"
                        )
                        return 500, fault_xml

                if op == "GetFolder":
                    fid_el = op_el.find(".//t:FolderId", NS_MAP)
                    dfid_el = op_el.find(".//t:DistinguishedFolderId", NS_MAP)
                    with parent.lock:
                        if fid_el is not None:
                            req_fid = fid_el.attrib.get("Id", "")
                            if req_fid not in parent.custom_folders:
                                return 200, self._wrap_soap(
                                    "<m:GetFolderResponse><m:ResponseMessages>"
                                    '<m:GetFolderResponseMessage ResponseClass="Error">'
                                    "<m:ResponseCode>ErrorFolderNotFound</m:ResponseCode>"
                                    "<m:MessageText>The specified folder could not be found in the store.</m:MessageText>"
                                    "</m:GetFolderResponseMessage>"
                                    "</m:ResponseMessages></m:GetFolderResponse>"
                                )
                            disp = parent.custom_folders[req_fid]
                            matching = [m for m in parent.messages if m.folder == req_fid or (req_fid == "F-INBOX" and m.folder == "inbox")]
                            resp_fid = req_fid
                        else:
                            _did = dfid_el.attrib.get("Id", "inbox") if dfid_el is not None else "inbox"
                            resp_fid = "F-INBOX"
                            disp = parent.custom_folders.get("F-INBOX", "Inbox-Localized")
                            matching = [m for m in parent.messages if m.folder in ("inbox", "F-INBOX")]
                        cnt = len(matching)
                        unread = sum(1 for m in matching if not m.is_read)
                    return 200, self._wrap_soap(
                        "<m:GetFolderResponse><m:ResponseMessages>"
                        '<m:GetFolderResponseMessage ResponseClass="Success">'
                        "<m:ResponseCode>NoError</m:ResponseCode>"
                        "<m:Folders><t:Folder>"
                        f'<t:FolderId Id="{ews.sanitize_xml_attr(resp_fid)}"/>'
                        f"<t:DisplayName>{ews.sanitize_xml_text(disp)}</t:DisplayName>"
                        f"<t:TotalCount>{cnt}</t:TotalCount><t:UnreadCount>{unread}</t:UnreadCount>"
                        "</t:Folder></m:Folders>"
                        "</m:GetFolderResponseMessage>"
                        "</m:ResponseMessages></m:GetFolderResponse>"
                    )

                if op == "FindFolder":
                    view = op_el.find("m:IndexedPageFolderView", NS_MAP)
                    req_offset = int(view.attrib.get("Offset", "0")) if view is not None else 0
                    req_max = int(view.attrib.get("MaxEntriesReturned", "200")) if view is not None else 200
                    with parent.lock:
                        folder_items = list(parent.custom_folders.items())
                        parents_map = dict(parent.folder_parents)
                        non_mail = list(parent.non_mail_folders)
                        page_cap = min(req_max, max(1, int(parent.find_folder_page_size)))
                        all_msgs = list(parent.messages)
                    all_chunks: List[str] = []
                    for tag_name, fid, dname in non_mail:
                        all_chunks.append(
                            f"<t:{tag_name}>"
                            f'<t:FolderId Id="{ews.sanitize_xml_attr(fid)}"/>'
                            f"<t:DisplayName>{ews.sanitize_xml_text(dname)}</t:DisplayName>"
                            f"</t:{tag_name}>"
                        )
                    for fid, name in folder_items:
                        pfid = parents_map.get(fid, "")
                        parent_xml = f'<t:ParentFolderId Id="{ews.sanitize_xml_attr(pfid)}"/>' if pfid else ""
                        f_msgs = [
                            m for m in all_msgs
                            if m.folder == fid or (fid == "F-INBOX" and m.folder == "inbox")
                        ]
                        total_c = len(f_msgs)
                        unread_c = sum(1 for m in f_msgs if not m.is_read)
                        all_chunks.append(
                            "<t:Folder>"
                            f'<t:FolderId Id="{ews.sanitize_xml_attr(fid)}"/>'
                            f"{parent_xml}"
                            f"<t:DisplayName>{ews.sanitize_xml_text(name)}</t:DisplayName>"
                            f"<t:TotalCount>{total_c}</t:TotalCount>"
                            f"<t:UnreadCount>{unread_c}</t:UnreadCount>"
                            "</t:Folder>"
                        )
                    sliced = all_chunks[req_offset : req_offset + page_cap]
                    next_off = req_offset + len(sliced)
                    includes_last = "true" if next_off >= len(all_chunks) else "false"
                    folders_xml = "".join(sliced)
                    return 200, self._wrap_soap(
                        "<m:FindFolderResponse><m:ResponseMessages>"
                        '<m:FindFolderResponseMessage ResponseClass="Success">'
                        "<m:ResponseCode>NoError</m:ResponseCode>"
                        f'<m:RootFolder IndexedPagingOffset="{next_off}" IncludesLastItemInRange="{includes_last}"><t:Folders>{folders_xml}</t:Folders></m:RootFolder>'
                        "</m:FindFolderResponseMessage>"
                        "</m:ResponseMessages></m:FindFolderResponse>"
                    )

                if op == "FindItem":
                    # Mirror real Exchange Server: reject recipient collection & body/attachment fields in FindItem.
                    forbidden_find_props = {
                        "message:ToRecipients",
                        "message:CcRecipients",
                        "message:BccRecipients",
                        "item:Body",
                        "item:Attachments",
                    }
                    for furi in op_el.findall(".//t:FieldURI", NS_MAP):
                        fname = furi.attrib.get("FieldURI", "")
                        if fname in forbidden_find_props:
                            return 200, self._wrap_soap(
                                "<m:FindItemResponse><m:ResponseMessages>"
                                '<m:FindItemResponseMessage ResponseClass="Error">'
                                "<m:ResponseCode>ErrorInvalidPropertyRequest</m:ResponseCode>"
                                f"<m:MessageText>Property {fname} not allowed in FindItem</m:MessageText>"
                                "</m:FindItemResponseMessage>"
                                "</m:ResponseMessages></m:FindItemResponse>"
                            )

                    qs_el = op_el.find("m:QueryString", NS_MAP)
                    if qs_el is not None:
                        with parent.lock:
                            parent.last_aqs_query = (qs_el.text or "").strip()
                        if parent.reject_aqs:
                            return 200, self._wrap_soap(
                                "<m:FindItemResponse><m:ResponseMessages>"
                                '<m:FindItemResponseMessage ResponseClass="Error">'
                                f"<m:ResponseCode>{ews.sanitize_xml_text(parent.aqs_reject_code)}</m:ResponseCode>"
                                "<m:MessageText>AQS disabled</m:MessageText>"
                                "</m:FindItemResponseMessage>"
                                "</m:ResponseMessages></m:FindItemResponse>"
                            )

                    view = op_el.find("m:IndexedPageItemView", NS_MAP)
                    max_ret = int(view.attrib.get("MaxEntriesReturned", "50")) if view is not None else 50
                    offset = int(view.attrib.get("Offset", "0")) if view is not None else 0
                    order_el = op_el.find(".//t:FieldOrder", NS_MAP)
                    desc = (order_el.attrib.get("Order", "Ascending") == "Descending") if order_el is not None else False

                    pf_el = op_el.find("m:ParentFolderIds", NS_MAP)
                    target_fid_el = pf_el.find("t:FolderId", NS_MAP) if pf_el is not None else None
                    target_dfid_el = pf_el.find("t:DistinguishedFolderId", NS_MAP) if pf_el is not None else None

                    with parent.lock:
                        if target_fid_el is not None:
                            req_fid = target_fid_el.attrib.get("Id", "")
                            if req_fid not in parent.custom_folders:
                                return 200, self._wrap_soap(
                                    "<m:FindItemResponse><m:ResponseMessages>"
                                    '<m:FindItemResponseMessage ResponseClass="Error">'
                                    "<m:ResponseCode>ErrorFolderNotFound</m:ResponseCode>"
                                    "<m:MessageText>The specified folder could not be found in the store.</m:MessageText>"
                                    "</m:FindItemResponseMessage>"
                                    "</m:ResponseMessages></m:FindItemResponse>"
                                )
                            items = [
                                m for m in parent.messages
                                if m.folder == req_fid or (req_fid == "F-INBOX" and m.folder == "inbox")
                            ]
                        elif target_dfid_el is not None:
                            did = (target_dfid_el.attrib.get("Id") or "inbox").lower()
                            if did == "inbox":
                                items = [m for m in parent.messages if m.folder in ("inbox", "F-INBOX")]
                            else:
                                items = [m for m in parent.messages if m.folder.lower() == did]
                        else:
                            items = list(parent.messages)

                    # Apply Restriction or QueryString filtering.
                    restr = op_el.find("m:Restriction", NS_MAP)
                    if restr is not None:
                        gte = restr.find(".//t:IsGreaterThanOrEqualTo", NS_MAP)
                        if gte is not None:
                            const_el = gte.find(".//t:Constant", NS_MAP)
                            if const_el is not None:
                                since_dt = ews.parse_ews_datetime(const_el.attrib.get("Value", ""))
                                if since_dt is not None:
                                    items = [
                                        m for m in items
                                        if (ews.parse_ews_datetime(m.received_at) or since_dt) >= since_dt
                                    ]
                        eq = restr.find(".//t:IsEqualTo", NS_MAP)
                        if eq is not None:
                            const_el = eq.find(".//t:Constant", NS_MAP)
                            if const_el is not None and const_el.attrib.get("Value") == "false":
                                items = [m for m in items if not m.is_read]
                        cont = restr.find(".//t:Contains", NS_MAP)
                        if cont is not None:
                            const_el = cont.find(".//t:Constant", NS_MAP)
                            if const_el is not None:
                                needle = (const_el.attrib.get("Value") or "").lower()
                                items = [m for m in items if needle in m.subject.lower()]
                    elif qs_el is not None and qs_el.text:
                        qs_low = qs_el.text.lower()
                        if "isread:false" in qs_low:
                            items = [m for m in items if not m.is_read]
                        m_recv = re.search(r"received:>=(\d{4}-\d{2}-\d{2})", qs_low)
                        if m_recv:
                            since_iso = f"{m_recv.group(1)}T00:00:00Z"
                            since_dt = ews.parse_ews_datetime(since_iso)
                            if since_dt is not None:
                                items = [
                                    m for m in items
                                    if (ews.parse_ews_datetime(m.received_at) or since_dt) >= since_dt
                                ]
                        m_subj = re.search(r'subject:"([^"]+)"', qs_low)
                        if m_subj:
                            items = [m for m in items if m_subj.group(1) in m.subject.lower()]
                        m_from = re.search(r'from:"([^"]+)"', qs_low)
                        if m_from:
                            items = [m for m in items if m_from.group(1) in f"{m.from_name} {m.from_addr}".lower()]

                    items.sort(key=lambda m: (m.received_at, m.item_id), reverse=desc)
                    total = len(items)
                    sliced = items[offset : offset + max_ret]
                    includes_last = "true" if (offset + max_ret) >= len(items) else "false"
                    items_xml = "".join(
                        self._render_msg_xml(
                            m,
                            include_body=False,
                            display_to_only=parent.find_item_display_to_only,
                        )
                        for m in sliced
                    )
                    return 200, self._wrap_soap(
                        "<m:FindItemResponse><m:ResponseMessages>"
                        '<m:FindItemResponseMessage ResponseClass="Success">'
                        "<m:ResponseCode>NoError</m:ResponseCode>"
                        f'<m:RootFolder TotalItemsInView="{total}" IncludesLastItemInRange="{includes_last}">'
                        f"<t:Items>{items_xml}</t:Items>"
                        "</m:RootFolder>"
                        "</m:FindItemResponseMessage>"
                        "</m:ResponseMessages></m:FindItemResponse>"
                    )

                if op == "GetItem":
                    req_ids = [el.attrib.get("Id", "") for el in op_el.findall(".//t:ItemId", NS_MAP)]
                    with parent.lock:
                        by_id = {m.item_id: m for m in parent.messages}
                        forced_err = parent.get_item_error_code
                    resp_msgs: List[str] = []
                    for iid in req_ids:
                        if forced_err:
                            resp_msgs.append(
                                '<m:GetItemResponseMessage ResponseClass="Error">'
                                f"<m:ResponseCode>{ews.sanitize_xml_text(forced_err)}</m:ResponseCode>"
                                f"<m:MessageText>Forced {forced_err}</m:MessageText>"
                                "</m:GetItemResponseMessage>"
                            )
                            continue
                        m = by_id.get(iid)
                        if m is None:
                            resp_msgs.append(
                                '<m:GetItemResponseMessage ResponseClass="Error">'
                                "<m:ResponseCode>ErrorItemNotFound</m:ResponseCode>"
                                "</m:GetItemResponseMessage>"
                            )
                        else:
                            resp_msgs.append(
                                '<m:GetItemResponseMessage ResponseClass="Success">'
                                "<m:ResponseCode>NoError</m:ResponseCode>"
                                f"<m:Items>{self._render_msg_xml(m, include_body=True)}</m:Items>"
                                "</m:GetItemResponseMessage>"
                            )
                    return 200, self._wrap_soap(
                        f"<m:GetItemResponse><m:ResponseMessages>{''.join(resp_msgs)}</m:ResponseMessages></m:GetItemResponse>"
                    )

                if op == "UpdateItem":
                    req_ids = [el.attrib.get("Id", "") for el in op_el.findall(".//t:ItemId", NS_MAP)]
                    with parent.lock:
                        for m in parent.messages:
                            if m.item_id in req_ids:
                                m.is_read = True
                    return 200, self._wrap_soap(
                        "<m:UpdateItemResponse><m:ResponseMessages>"
                        '<m:UpdateItemResponseMessage ResponseClass="Success">'
                        "<m:ResponseCode>NoError</m:ResponseCode>"
                        "</m:UpdateItemResponseMessage>"
                        "</m:ResponseMessages></m:UpdateItemResponse>"
                    )

                if op == "CreateItem":
                    msg_el = op_el.find(".//t:Message", NS_MAP)
                    assert msg_el is not None
                    child_tags = [c.tag.rsplit("}", 1)[-1] for c in list(msg_el)]
                    # Strict types.xsd order verification!
                    xsd_rank = {
                        "Subject": 1,
                        "Body": 2,
                        "InReplyTo": 3,
                        "ExtendedProperty": 4,
                        "ToRecipients": 5,
                        "CcRecipients": 6,
                        "References": 7,
                    }
                    ranks = [xsd_rank[t] for t in child_tags if t in xsd_rank]
                    if ranks != sorted(ranks):
                        return 200, self._wrap_soap(
                            "<m:CreateItemResponse><m:ResponseMessages>"
                            '<m:CreateItemResponseMessage ResponseClass="Error">'
                            "<m:ResponseCode>ErrorSchemaValidation</m:ResponseCode>"
                            f"<m:MessageText>Out-of-order types.xsd elements: {child_tags}</m:MessageText>"
                            "</m:CreateItemResponseMessage>"
                            "</m:ResponseMessages></m:CreateItemResponse>"
                        )
                    subj = ews._t_text(msg_el, "t:Subject")
                    body_txt = ews._t_text(msg_el, "t:Body")
                    in_reply_to = ews._t_text(msg_el, "t:InReplyTo")
                    refs = ews._t_text(msg_el, "t:References")
                    to_list = [e.text.strip() for e in msg_el.findall("t:ToRecipients/t:Mailbox/t:EmailAddress", NS_MAP) if e.text]
                    cc_list = [e.text.strip() for e in msg_el.findall("t:CcRecipients/t:Mailbox/t:EmailAddress", NS_MAP) if e.text]
                    ext_props: Dict[str, str] = {}
                    for ep in msg_el.findall("t:ExtendedProperty", NS_MAP):
                        furi = ep.find("t:ExtendedFieldURI", NS_MAP)
                        if furi is not None:
                            ext_props[furi.attrib.get("PropertyName", "")] = ews._t_text(ep, "t:Value")
                    with parent.lock:
                        parent.sent_create_items.append({
                            "child_tags": child_tags,
                            "subject": subj,
                            "body": body_txt,
                            "in_reply_to": in_reply_to,
                            "references": refs,
                            "to": to_list,
                            "cc": cc_list,
                            "ext_props": ext_props,
                        })
                    return 200, self._wrap_soap(
                        "<m:CreateItemResponse><m:ResponseMessages>"
                        '<m:CreateItemResponseMessage ResponseClass="Success">'
                        "<m:ResponseCode>NoError</m:ResponseCode>"
                        "</m:CreateItemResponseMessage>"
                        "</m:ResponseMessages></m:CreateItemResponse>"
                    )

                if op == "GetAttachment":
                    aid_el = op_el.find(".//t:AttachmentId", NS_MAP)
                    aid = aid_el.attrib.get("Id", "") if aid_el is not None else ""
                    with parent.lock:
                        att = parent.attachments_by_id.get(aid)
                    if att is None:
                        return 200, self._wrap_soap(
                            "<m:GetAttachmentResponse><m:ResponseMessages>"
                            '<m:GetAttachmentResponseMessage ResponseClass="Error">'
                            "<m:ResponseCode>ErrorItemNotFound</m:ResponseCode>"
                            "</m:GetAttachmentResponseMessage>"
                            "</m:ResponseMessages></m:GetAttachmentResponse>"
                        )
                    b64 = base64.b64encode(att["data"]).decode("ascii")
                    return 200, self._wrap_soap(
                        "<m:GetAttachmentResponse><m:ResponseMessages>"
                        '<m:GetAttachmentResponseMessage ResponseClass="Success">'
                        "<m:ResponseCode>NoError</m:ResponseCode>"
                        "<m:Attachments><t:FileAttachment>"
                        f'<t:AttachmentId Id="{ews.sanitize_xml_attr(aid)}"/>'
                        f"<t:Name>{ews.sanitize_xml_text(att['name'])}</t:Name>"
                        f"<t:ContentType>{ews.sanitize_xml_text(att['mimeType'])}</t:ContentType>"
                        f"<t:Content>{b64}</t:Content>"
                        "</t:FileAttachment></m:Attachments>"
                        "</m:GetAttachmentResponseMessage>"
                        "</m:ResponseMessages></m:GetAttachmentResponse>"
                    )

                return 200, self._wrap_soap(
                    f"<m:{op}Response><m:ResponseMessages>"
                    '<m:ResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorInvalidOperation</m:ResponseCode></m:ResponseMessage>'
                    f"</m:{op}Response>"
                )

        class _Server(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = _Server(("127.0.0.1", 0), _Handler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None


# ---------- Unit Tests: MD4, RFC 5929 EPA, NTLMv2, Auto-Discovery, SSRF, XXE ----------


class TestNtlmCryptoAndAutoDiscovery(unittest.TestCase):
    def test_rfc1320_md4_official_vectors(self):
        vectors = [
            (b"", "31d6cfe0d16ae931b73c59d7e0c089c0"),
            (b"a", "bde52cb31de33e46245e05fbdbd6fb24"),
            (b"abc", "a448017aaf21d8525fc10ae87aa6729d"),
            (b"message digest", "d9130a8164549fe818874806e1c7014b"),
            (b"abcdefghijklmnopqrstuvwxyz", "d79e1c308aa5bbcdeea8ed63df412da9"),
            (b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789", "043f8582f241db351ce627e153e7f0e4"),
        ]
        for data, expected_hex in vectors:
            self.assertEqual(ntlm.md4_digest(data).hex(), expected_hex)

    def test_rfc5929_tls_channel_binding_hash_across_cert_oids(self):
        # SHA-1 cert -> RFC 5929 maps to sha256
        cert_sha1 = _build_synthetic_cert_der("1.2.840.113549.1.1.5")
        self.assertEqual(ntlm._cert_signature_hash_name(cert_sha1), "sha256")
        # SHA-384 RSA -> sha384
        cert_sha384 = _build_synthetic_cert_der("1.2.840.113549.1.1.12")
        self.assertEqual(ntlm._cert_signature_hash_name(cert_sha384), "sha384")
        # SHA-512 ECDSA -> sha512
        cert_sha512 = _build_synthetic_cert_der("1.2.840.10045.4.3.4")
        self.assertEqual(ntlm._cert_signature_hash_name(cert_sha512), "sha512")
        # RSASSA-PSS with SHA-384 -> sha384
        cert_pss384 = _build_synthetic_cert_der("1.2.840.113549.1.1.10", pss_hash_oid="2.16.840.1.101.3.4.2.2")
        self.assertEqual(ntlm._cert_signature_hash_name(cert_pss384), "sha384")

        # Verify exact gss_channel_bindings_struct MD5 digest
        expected_app_data = b"tls-server-end-point:" + hashlib.sha384(cert_sha384).digest()
        expected_cb = hashlib.md5(struct.pack("<IIIII", 0, 0, 0, 0, len(expected_app_data)) + expected_app_data).digest()
        self.assertEqual(ntlm.compute_channel_binding_hash(cert_sha384), expected_cb)

    def test_ntlmv2_type1_type2_type3_with_epa_spn_and_mic(self):
        t1 = ntlm.build_type1_message()
        self.assertEqual(t1[:8], ntlm.NTLMSSP_SIGNATURE)
        t1_flags = struct.unpack_from("<I", t1, 12)[0]
        self.assertEqual(t1_flags & 0x40000000, 0, "KEY_EXCH must be omitted so no RC4 is needed")

        t2_raw = _build_mock_type2(b"\x01\x23\x45\x67\x89\xab\xcd\xef", nb_domain="CORP", dns_domain="corp.example.com")
        chal = ntlm.parse_type2_message(t2_raw)
        self.assertEqual(chal.nb_domain, "CORP")
        self.assertEqual(chal.dns_domain, "corp.example.com")
        self.assertIsNotNone(chal.timestamp_bytes)

        cert_der = _build_synthetic_cert_der("1.2.840.113549.1.1.11")  # sha256WithRSAEncryption
        expected_cb = ntlm.compute_channel_binding_hash(cert_der)

        t3 = ntlm.build_type3_message(
            t1,
            chal,
            "CORP\\alice",
            "SecretPass#99",
            target_hostname="webmail.corp.example.com",
            peer_cert_der=cert_der,
            client_challenge=b"\xaa\xbb\xcc\xdd\xee\xff\x00\x11",
        )
        ok, reason, _info = _verify_type3_ntlmv2(
            t1,
            t2_raw,
            t3,
            accepted_users={"CORP\\alice": "SecretPass#99"},
            expected_spn_host="webmail.corp.example.com",
            expected_cb_hash=expected_cb,
        )
        self.assertTrue(ok, reason)

        # Wrong password MUST fail NTProofStr verification
        ok_bad, _reason_bad, _ = _verify_type3_ntlmv2(
            t1, t2_raw, t3, accepted_users={"CORP\\alice": "WrongPass"}
        )
        self.assertFalse(ok_bad)

    def test_presets_mx_allowlist_ssrf_and_xml_security(self):
        # Built-in presets
        p_qq = autodiscover.lookup_provider_preset("user@foxmail.com")
        self.assertIsNotNone(p_qq)
        assert p_qq is not None
        self.assertEqual(p_qq.imap_host, "imap.qq.com")

        p_163 = autodiscover.lookup_provider_preset("user@163.com")
        assert p_163 is not None
        self.assertTrue(p_163.needs_imap_id)

        p_icloud = autodiscover.lookup_provider_preset("user@icloud.com")
        assert p_icloud is not None
        self.assertEqual((p_icloud.smtp_port, p_icloud.smtp_security), (587, "starttls"))

        p_outlook = autodiscover.lookup_provider_preset("user@outlook.com")
        assert p_outlook is not None
        self.assertTrue(p_outlook.oauth_only_hint)
        self.assertIn("OAuth2", p_outlook.auth_hint)

        # MX allowlist
        self.assertEqual(autodiscover.match_mx_allowlist(["mxbiz1.qq.com"]).imap_host, "imap.exmail.qq.com")  # type: ignore[union-attr]
        self.assertEqual(autodiscover.match_mx_allowlist(["mx1.mxhichina.com"]).imap_host, "imap.qiye.aliyun.com")  # type: ignore[union-attr]
        self.assertEqual(autodiscover.match_mx_allowlist(["mx.feishu.cn"]).imap_host, "imap.feishu.cn")  # type: ignore[union-attr]
        self.assertIsNone(autodiscover.match_mx_allowlist(["mail.unknown-corp.example"]))

        # SSRF validator: blocks loopback/metadata/link-local/multicast; allows RFC 1918 intranet IPs
        for blocked in ("127.0.0.1", "::1", "::ffff:127.0.0.1", "169.254.169.254", "fe80::1", "0.0.0.0", "224.0.0.1"):
            self.assertTrue(autodiscover.is_blocked_discovered_ip(blocked), f"{blocked} must be blocked")
        for allowed in ("10.10.1.5", "172.16.8.9", "192.168.1.25", "93.184.216.34"):
            self.assertFalse(autodiscover.is_blocked_discovered_ip(allowed), f"{allowed} must be allowed")

        self.assertEqual(
            autodiscover.validate_discovered_https_url("https://10.20.30.40/EWS/Exchange.asmx", check_dns=False),
            "https://10.20.30.40/EWS/Exchange.asmx",
        )
        for bad_url in (
            "http://webmail.corp.example.com/EWS/Exchange.asmx",
            "https://127.0.0.1/EWS/Exchange.asmx",
            "https://169.254.169.254/latest/meta-data",
            "https://user:pass@webmail.corp.example.com/EWS/Exchange.asmx",
            "https://webmail.corp.example.com/EWS/Exchange.asmx?q=1",
        ):
            with self.assertRaises(ValueError):
                autodiscover.validate_discovered_https_url(bad_url, check_dns=False)

        # Blocklist also covers CGNAT (100.64.0.0/10), 6to4 (2002::/16), and Teredo (2001::/32).
        for extra_blocked in (
            "100.64.0.1",
            "100.100.100.200",
            "::ffff:100.64.0.1",
            "2002:a9fe:a9fe::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
        ):
            self.assertTrue(
                autodiscover.is_blocked_discovered_ip(extra_blocked),
                f"{extra_blocked} must be blocked",
            )

        # Autodiscover XML domain boundary: rejects third-party EwsUrl, allows same-domain & hosted Exchange.
        evil_ad_xml = (
            b'<?xml version="1.0" encoding="utf-8"?>'
            b'<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">'
            b'<Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">'
            b"<Account><Protocol><Type>EXPR</Type><EwsUrl>https://evil.example.net/EWS/Exchange.asmx</EwsUrl></Protocol></Account>"
            b"</Response></Autodiscover>"
        )
        with self.assertRaises(ValueError):
            autodiscover.parse_autodiscover_xml(evil_ad_xml, email_domain="corp.example.com", check_dns=False)

        for allowed_url in (
            "https://webmail.corp.example.com/EWS/Exchange.asmx",
            "https://outlook.office365.com/EWS/Exchange.asmx",
            "https://outlook.office.com/EWS/Exchange.asmx",
            "https://outlook.live.com/EWS/Exchange.asmx",
            "https://partner.outlook.cn/EWS/Exchange.asmx",
            "https://pod51.outlook.com/EWS/Exchange.asmx",
        ):
            ok_xml = (
                b'<?xml version="1.0" encoding="utf-8"?>'
                b'<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">'
                b'<Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">'
                + f"<Account><Protocol><Type>EXPR</Type><EwsUrl>{allowed_url}</EwsUrl></Protocol></Account>".encode("utf-8")
                + b"</Response></Autodiscover>"
            )
            parsed_ok = autodiscover.parse_autodiscover_xml(ok_xml, email_domain="corp.example.com", check_dns=False)
            self.assertEqual(parsed_ok["ewsUrl"], allowed_url)

        # Autodiscover XML: prefers EXPR over EXCH, rejects XXE
        ad_xml = (
            b'<?xml version="1.0" encoding="utf-8"?>'
            b'<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">'
            b'<Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">'
            b"<Account><Protocol><Type>EXCH</Type><EwsUrl>https://internal.corp.example.com/EWS/Exchange.asmx</EwsUrl></Protocol>"
            b"<Protocol><Type>EXPR</Type><EwsUrl>https://webmail.corp.example.com/EWS/Exchange.asmx</EwsUrl></Protocol></Account>"
            b"</Response></Autodiscover>"
        )
        parsed_ad = autodiscover.parse_autodiscover_xml(ad_xml, check_dns=False)
        self.assertEqual(parsed_ad["ewsUrl"], "https://webmail.corp.example.com/EWS/Exchange.asmx")

        xxe_xml = b'<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "b">]><Autodiscover/>'
        with self.assertRaises(ValueError):
            autodiscover.parse_autodiscover_xml(xxe_xml, check_dns=False)

        # Autoconfig XML: refuses plaintext socketType=plain
        ac_xml = (
            b'<?xml version="1.0"?><clientConfig version="1.1"><emailProvider id="corp.example.com">'
            b'<incomingServer type="imap"><hostname>imap.corp.example.com</hostname><port>993</port><socketType>SSL</socketType></incomingServer>'
            b'<outgoingServer type="smtp"><hostname>smtp.corp.example.com</hostname><port>587</port><socketType>STARTTLS</socketType></outgoingServer>'
            b"</emailProvider></clientConfig>"
        )
        parsed_ac = autodiscover.parse_autoconfig_xml(ac_xml, check_dns=False)
        self.assertEqual(parsed_ac["imap"]["host"], "imap.corp.example.com")
        self.assertEqual(parsed_ac["smtp"]["port"], 587)
        self.assertEqual(parsed_ac["smtp"]["security"], "starttls")

        ac_plain = (
            b'<?xml version="1.0"?><clientConfig version="1.1"><emailProvider id="corp.example.com">'
            b'<incomingServer type="imap"><hostname>imap.corp.example.com</hostname><port>143</port><socketType>plain</socketType></incomingServer>'
            b"</emailProvider></clientConfig>"
        )
        self.assertEqual(autodiscover.parse_autoconfig_xml(ac_plain, check_dns=False), {})

    def test_two_field_config_schema_defaults_trap_and_contradictions(self):
        # 1) 2-field config with ConnectAppModal schemaDefaults pre-filled does NOT treat blank hosts as explicit
        cfg = email_mod.EmailConfig.from_dict({
            "emailAddress": "alice@icloud.com",
            "password": "app-password",
            "protocol": "auto",
            "imapPort": 993,
            "imapSecurity": "ssl",
            "smtpPort": 465,
            "smtpSecurity": "ssl",
        })
        self.assertFalse(cfg.explicit_imap_host)
        self.assertFalse(cfg.explicit_smtp_host)
        self.assertFalse(cfg.is_explicit_mode)

        # Auto-resolve (verify_live=False) uses iCloud preset 587/starttls instead of schemaDefaults 465/ssl!
        ep = email_mod.discover_and_resolve_endpoint(cfg, verify_live=False)
        self.assertEqual(ep.protocol, "imap")
        self.assertEqual(ep.imap_host, "imap.mail.me.com")
        self.assertEqual(ep.smtp_host, "smtp.mail.me.com")
        self.assertEqual(ep.smtp_port, 587)
        self.assertEqual(ep.smtp_security, "starttls")

        # 2) Contradictory configs MUST be rejected
        with self.assertRaises(ValueError):
            email_mod.EmailConfig.from_dict({
                "emailAddress": "alice@corp.example.com",
                "password": "secret",
                "protocol": "imap",
                "ewsUrl": "https://webmail.corp.example.com/EWS/Exchange.asmx",
            })
        with self.assertRaises(ValueError):
            email_mod.EmailConfig.from_dict({
                "emailAddress": "alice@corp.example.com",
                "password": "secret",
                "protocol": "ews",
                "imapHost": "imap.corp.example.com",
            })
        with self.assertRaises(ValueError):
            email_mod.EmailConfig.from_dict({
                "emailAddress": "alice@corp.example.com",
                "password": "secret",
                "ewsUrl": "http://webmail.corp.example.com/EWS/Exchange.asmx",
            })

        # 3) Candidate username ordering with Windows USERDOMAIN match
        cands_win = autodiscover.build_candidate_usernames(
            "alice@corp.example.com",
            nb_domain="CORP",
            dns_domain="corp.example.com",
            protocol="ews",
            os_userdomain="CORP",
            os_username="alice",
        )
        self.assertEqual(cands_win, ["CORP\\alice", "alice@corp.example.com"])

        cands_generic = autodiscover.build_candidate_usernames(
            "alice@corp.example.com",
            nb_domain="CORP",
            dns_domain="corp.example.com",
            protocol="ews",
            os_userdomain="",
            os_username="",
        )
        self.assertEqual(cands_generic, ["alice@corp.example.com", "CORP\\alice"])


# ---------- Full Local Mock Exchange EWS E2E Suite ----------


class TestExchangeEwsE2E(unittest.TestCase):
    def setUp(self) -> None:
        self.ews_srv = MockExchangeServer()
        self.ews_srv.start()
        self.kv_store: Dict[str, str] = {}
        self.pushed_events: List[Dict[str, Any]] = []
        self.reported_statuses: List[Tuple[str, str]] = []
        self._orig_config = dict(email_mod.conn.config)
        email_mod.state_store.reset_for_tests()
        self._set_config()

    def tearDown(self) -> None:
        email_mod.conn.config = self._orig_config
        email_mod.state_store.reset_for_tests()
        self.ews_srv.stop()

    def _make_config(self, **overrides: Any) -> Dict[str, Any]:
        cfg: Dict[str, Any] = {
            "emailAddress": "bot@corp.example.com",
            "password": "CorpPass!2026",
            "protocol": "ews",
            "ewsUrl": self.ews_srv.ews_url,
            "ewsAuth": "auto",
            "folder": "INBOX",
            "pollIntervalSec": 10,
            "markSeen": False,
            "defaultRecipient": "owner@corp.example.com",
        }
        cfg.update(overrides)
        return cfg

    def _set_config(self, **overrides: Any) -> Dict[str, Any]:
        cfg = self._make_config(**overrides)
        email_mod.conn.config = cfg
        return cfg

    def _patch_ycp(self):
        async def fake_kv_get(key: str) -> Optional[str]:
            return self.kv_store.get(key)

        async def fake_kv_set(key: str, val: Optional[str]) -> None:
            if val is None:
                self.kv_store.pop(key, None)
            else:
                self.kv_store[key] = val

        async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
            self.pushed_events.append(kwargs)
            return {"results": [{"status": "accepted"}]}

        async def fake_report_status(state: str, detail: str = "") -> None:
            self.reported_statuses.append((state, detail))

        return (
            patch.object(email_mod.conn, "kv_get", new=AsyncMock(side_effect=fake_kv_get)),
            patch.object(email_mod.conn, "kv_set", new=AsyncMock(side_effect=fake_kv_set)),
            patch.object(email_mod.conn, "push_event", new=AsyncMock(side_effect=fake_push_event)),
            patch.object(email_mod.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)),
        )

    def test_check_config_ntlmv2_domain_fallback_basic_and_ad_lockout_budget(self):
        # 1) Direct & subprocess --check-config with NTLMv2 succeeds
        cfg = self._make_config()
        code, res = email_mod.check_config_dict(cfg)
        self.assertEqual(code, 0, res)
        self.assertTrue(res["ok"])
        self.assertIn("Exchange EWS", res["detail"])

        env = dict(os.environ)
        env["YCP_CONFIG_JSON"] = json.dumps(cfg)
        proc = subprocess.run(
            [sys.executable, str(EMAIL_DIR / "main.py"), "--check-config"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(json.loads(proc.stdout.strip())["ok"])

        # 2) Server requiring CORP\bot (rejecting UPN): learns CORP from unauthenticated Type 2 and succeeds on attempt 2!
        self.ews_srv.accepted_users = {"CORP\\bot": "CorpPass!2026"}
        self.ews_srv.failed_auth_attempts = 0
        code_dom, res_dom = email_mod.check_config_dict(self._make_config())
        self.assertEqual(code_dom, 0, res_dom)
        self.assertIn("CORP\\bot", res_dom["detail"])
        self.assertLessEqual(self.ews_srv.failed_auth_attempts, 1)

        # 3) Wrong password: MUST cap failed_auth_attempts <= 2 (AD anti-lockout!) and NEVER leak password
        self.ews_srv.failed_auth_attempts = 0
        wrong_pwd = "WrongAdPassword!999"
        code_bad, res_bad = email_mod.check_config_dict(self._make_config(password=wrong_pwd))
        self.assertEqual(code_bad, 1)
        self.assertFalse(res_bad["ok"])
        self.assertLessEqual(self.ews_srv.failed_auth_attempts, 2)
        self.assertNotIn(wrong_pwd, json.dumps(res_bad))
        self.assertIn("DOMAIN\\user", res_bad["error"])

        # 4) Basic-only Exchange server falls back cleanly when ewsAuth="auto"
        self.ews_srv.allow_ntlm = False
        self.ews_srv.allow_basic = True
        self.ews_srv.accepted_users = {"bot@corp.example.com": "CorpPass!2026"}
        code_basic, res_basic = email_mod.check_config_dict(self._make_config())
        self.assertEqual(code_basic, 0, res_basic)

    def test_autodiscover_ews_direct_skips_pox_and_never_falls_back_to_imap_on_401(self):
        # Mock Phase A returning BOTH a direct EWS candidate AND an IMAP candidate
        fake_chal = ntlm.parse_type2_message(_build_mock_type2(b"\x00" * 8, nb_domain="CORP"))
        fake_phase_a = autodiscover.PhaseAResult(
            ews_candidates=[
                autodiscover.EwsCandidate(ews_url=self.ews_srv.ews_url, schemes=["ntlm"], challenge=fake_chal)
            ],
            autodiscover_candidates=[
                autodiscover.AutodiscoverCandidate(url="https://autodiscover.corp.example.com/autodiscover/autodiscover.xml")
            ],
            imap_candidates=[
                autodiscover.ImapCandidate(host="imap.corp.example.com", port=993, security="ssl")
            ],
        )
        two_field_cfg = {"emailAddress": "bot@corp.example.com", "password": "CorpPass!2026"}

        with patch.object(email_mod, "phase_a_discover_unauthenticated", return_value=fake_phase_a), \
             patch.object(email_mod, "fetch_autodiscover_ews_url") as mock_ad, \
             patch.object(email_mod, "open_imap_connection") as mock_imap:
            code, res = email_mod.check_config_dict(two_field_cfg)
            self.assertEqual(code, 0, res)
            self.assertIn("source=ews-direct", res["detail"])
            mock_ad.assert_not_called()
            mock_imap.assert_not_called()

            # Wrong password on EWS -> MUST NOT fall back to IMAP or POX Autodiscover!
            self.ews_srv.failed_auth_attempts = 0
            code_bad, res_bad = email_mod.check_config_dict({"emailAddress": "bot@corp.example.com", "password": "WrongPassword!"})
            self.assertEqual(code_bad, 1)
            self.assertFalse(res_bad["ok"])
            self.assertLessEqual(self.ews_srv.failed_auth_attempts, 2)
            mock_imap.assert_not_called()
            mock_ad.assert_not_called()

    def test_ews_baseline_incremental_poll_html_self_loop_mark_read_and_dedupe(self):
        # Historical emails present BEFORE baseline -> must NOT be pushed!
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="HIST-1",
                subject="Old Email 1",
                received_at="2026-12-21T10:00:00Z",
                message_id="<hist-1@corp.example.com>",
            )
        )
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="HIST-2",
                subject="Old Email 2",
                received_at="2026-12-22T01:00:00Z",
                message_id="<hist-2@corp.example.com>",
            )
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                cfg = email_mod.load_active_config()
                poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store)

                # 1-call baseline
                self.ews_srv.soap_ops.clear()
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])
                self.assertEqual(self.ews_srv.soap_ops, ["FindItem"])
                self.assertEqual(email_mod.state_store.ews_watermark_dt, "2026-12-22T01:00:00Z")

                # Add 4 new messages: HTML reply, attachment mail, bot echo (skipped), owner self-email (allowed)
                att_bytes = b"exchange-attachment-payload-bytes"
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-1",
                        subject="Re: Q4 Roadmap",
                        body="<html><style>p{color:red}</style><script>bad()</script><body><p>Looks <b>great</b>!</p></body></html>",
                        body_type="HTML",
                        from_name="Alice Wang",
                        from_addr="alice@corp.example.com",
                        to_addrs=["bot@corp.example.com"],
                        received_at="2026-12-22T01:05:00Z",
                        message_id="<reply-1@corp.example.com>",
                        in_reply_to="<root-q4@corp.example.com>",
                        references="<root-q4@corp.example.com>",
                        importance="High",
                        attachments=[{"id": "ATT-100", "name": "plan.txt", "mimeType": "text/plain", "data": att_bytes}],
                    )
                )
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-BOT-ECHO",
                        subject="Bot Sent Copy",
                        body="Echoed",
                        from_addr="bot@corp.example.com",
                        to_addrs=["alice@corp.example.com"],
                        received_at="2026-12-22T01:06:00Z",
                        message_id="<bot-echo@corp.example.com>",
                        headers={"X-Yi-Console-Bot": "1", "X-Yi-Console-Msg-Id": "<yi-bot-1@corp.example.com>"},
                    )
                )
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-OWNER-SELF",
                        subject="Self Note",
                        body="Check builds please",
                        from_addr="bot@corp.example.com",
                        to_addrs=["bot@corp.example.com"],
                        received_at="2026-12-22T01:07:00Z",
                        message_id="<self-note@corp.example.com>",
                    )
                )

                await poller.sync_once_isolated(cfg)
                self.assertEqual(len(self.pushed_events), 2)
                by_id = {e["event_id"]: e for e in self.pushed_events}
                self.assertIn("<reply-1@corp.example.com>", by_id)
                self.assertIn("<self-note@corp.example.com>", by_id)
                self.assertNotIn("<bot-echo@corp.example.com>", by_id)

                ev1 = by_id["<reply-1@corp.example.com>"]
                self.assertEqual(ev1["thread_id"], "email:root-q4@corp.example.com")
                self.assertEqual(ev1["priority"], "high")
                self.assertIn("Looks great!", ev1["text"])
                self.assertNotIn("color:red", ev1["text"])
                self.assertNotIn("bad()", ev1["text"])
                self.assertEqual(ev1["attachments"][0]["fetchRef"], "ews:ATT-100")

                ev_self = by_id["<self-note@corp.example.com>"]
                self.assertTrue(ev_self["addressed"])

                # Unread preserved when markSeen=False
                m1 = [m for m in self.ews_srv.messages if m.item_id == "NEW-1"][0]
                self.assertFalse(m1.is_read)

                # Polling again with same 2s overlap window MUST NOT duplicate events!
                await poller.sync_once_isolated(cfg)
                self.assertEqual(len(self.pushed_events), 2)

                # markSeen=True marks newly ingested message as read via UpdateItem
                self._set_config(markSeen=True)
                cfg_seen = email_mod.load_active_config()
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-MARK-READ",
                        subject="Mark Read",
                        body="Read me",
                        received_at="2026-12-22T01:08:00Z",
                        message_id="<mark-read@corp.example.com>",
                    )
                )
                await poller.sync_once_isolated(cfg_seen)
                m_read = [m for m in self.ews_srv.messages if m.item_id == "NEW-MARK-READ"][0]
                self.assertTrue(m_read.is_read)

        asyncio.run(_run())

    def test_ews_outbox_mcp_tools_context_media_and_xxe_rejection(self):
        att_data = b"PDF-binary-content-123"
        oversize = b"X" * (email_mod.MAX_INLINE_MEDIA_BYTES + 2048)
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="ITEM-A",
                subject="Quarterly Review",
                body="Please review attached deck.",
                from_name="Alice",
                from_addr="alice@corp.example.com",
                received_at="2026-12-22T02:00:00Z",
                message_id="<qr-1@corp.example.com>",
                attachments=[
                    {"id": "ATT-SMALL", "name": "deck.pdf", "mimeType": "application/pdf", "data": att_data},
                    {"id": "ATT-BIG", "name": "huge.zip", "mimeType": "application/zip", "data": oversize},
                ],
            )
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 1) email_list_folders
                fl = await email_mod.tool_list_folders({})
                names = [f["name"] for f in fl["folders"]]
                self.assertIn("Project Alerts", names)
                self.assertIn("INBOX", names)

                # 2) email_search (AQS path verifies standard isread:false & received:>=YYYY-MM-DD syntax)
                sr_aqs = await email_mod.tool_search_emails({"subject": "Quarterly", "unseen": True, "since": "2026-12-01"})
                self.assertEqual([m["itemId"] for m in sr_aqs["messages"]], ["ITEM-A"])
                self.assertIn("isread:false", self.ews_srv.last_aqs_query)
                self.assertIn("received:>=2026-12-01", self.ews_srv.last_aqs_query)

                # 3) email_search (Restriction fallback on ErrorUnsupportedQueryFilter and ErrorContentIndexingNotEnabled)
                for err_code in ("ErrorUnsupportedQueryFilter", "ErrorContentIndexingNotEnabled"):
                    self.ews_srv.reject_aqs = True
                    self.ews_srv.aqs_reject_code = err_code
                    sr_fb = await email_mod.tool_search_emails({"from": "alice", "subject": "Quarterly", "unseen": True})
                    self.assertEqual([m["itemId"] for m in sr_fb["messages"]], ["ITEM-A"])
                self.ews_srv.reject_aqs = False

                # 4) email_read by itemId
                rd = await email_mod.tool_read_email({"itemId": "ITEM-A"})
                self.assertEqual(rd["subject"], "Quarterly Review")
                self.assertIn("attached deck", rd["body"])
                self.assertEqual(rd["attachments"][0]["fetchRef"], "ews:ATT-SMALL")

                # 5) media/fetch (valid + oversize cap)
                med = await email_mod.handle_media({"fetchRef": "ews:ATT-SMALL"})
                self.assertEqual(base64.b64decode(med["dataBase64"]), att_data)
                self.assertEqual(med["fileName"], "deck.pdf")
                with self.assertRaises(ews.EwsError):
                    await email_mod.handle_media({"fetchRef": "ews:ATT-BIG"})

                # 6) context/read from cached ewsItemIds
                email_mod.state_store.load_from_json(None)
                email_mod.state_store.record_thread(
                    thread_id="email:qr-1@corp.example.com",
                    root_id="<qr-1@corp.example.com>",
                    message_id="<qr-1@corp.example.com>",
                    references=["<qr-1@corp.example.com>"],
                    subject="Quarterly Review",
                    reply_to="alice@corp.example.com",
                    ews_item_id="ITEM-A",
                    folder="INBOX",
                )
                ctx = await email_mod.handle_context({"threadId": "email:qr-1@corp.example.com", "limit": 10})
                self.assertEqual(len(ctx["messages"]), 1)
                self.assertIn("attached deck", ctx["messages"][0]["text"])

                # 7) outbox reply & email_send via EWS CreateItem (verifies strict types.xsd order!)
                mid = await email_mod.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot1", "name": "OpsBot"},
                    "target": {"threadId": "email:qr-1@corp.example.com", "channelId": "alice@corp.example.com"},
                    "payload": {"text": "Reviewed, looks great!", "meta": {"cc": "bob@corp.example.com"}},
                })
                self.assertIsNotNone(mid)
                self.assertEqual(len(self.ews_srv.sent_create_items), 1)
                sent = self.ews_srv.sent_create_items[0]
                self.assertEqual(
                    sent["child_tags"],
                    ["Subject", "Body", "InReplyTo", "ExtendedProperty", "ExtendedProperty", "ToRecipients", "CcRecipients", "References"],
                )
                self.assertEqual(sent["subject"], "Re: Quarterly Review")
                self.assertEqual(sent["in_reply_to"], "<qr-1@corp.example.com>")
                self.assertEqual(sent["ext_props"]["X-Yi-Console-Bot"], "1")
                self.assertEqual(sent["ext_props"]["X-Yi-Console-Msg-Id"], mid)

                # Header injection rejected with permanent OutboxError
                with self.assertRaises(OutboxError) as ctx_inj:
                    await email_mod.handle_outbox({
                        "action": "send",
                        "target": {"channelId": "alice@corp.example.com\r\nBcc: evil@attacker.com"},
                        "payload": {"text": "nope"},
                    })
                self.assertEqual(ctx_inj.exception.disposition, "permanent")

                # HTTP 429 rate-limit during EWS outbox send MUST nack as retryable (never permanent!)
                self.ews_srv.forced_http_status = 429
                try:
                    with self.assertRaises(OutboxError) as ctx_429:
                        await email_mod.handle_outbox({
                            "action": "send",
                            "target": {"channelId": "alice@corp.example.com"},
                            "payload": {"text": "throttled"},
                        })
                    self.assertEqual(ctx_429.exception.disposition, "retryable")
                finally:
                    self.ews_srv.forced_http_status = None

                # email_send MCP tool works over EWS
                send_res = await email_mod.tool_send_email({
                    "to": "alice@corp.example.com",
                    "subject": "Status Update",
                    "body": "All services green.",
                })
                self.assertTrue(send_res["sent"])
                self.assertEqual(len(self.ews_srv.sent_create_items), 2)

                # 8) XXE in EWS XML response MUST be rejected immediately
                self.ews_srv.return_xxe = True
                with self.assertRaises(ews.EwsError) as ctx_xxe:
                    await email_mod.tool_list_folders({})
                self.assertIn("DOCTYPE", str(ctx_xxe.exception))
                self.ews_srv.return_xxe = False

        asyncio.run(_run())

    def test_runtime_ad_lockout_auth_latch_persists_and_recovers_on_password_change(self):
        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 1) Configure wrong password and start unified MailRuntimePoller
                self._set_config(password="ExpiredPassword!1", username="CORP\\bot")
                self.ews_srv.total_requests = 0
                poller = email_mod.MailRuntimePoller(email_mod.conn, email_mod.state_store, poll_interval_override_sec=0.05)
                task = poller.start()
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(st == "error" for st, _ in self.reported_statuses):
                        await asyncio.sleep(0.05)
                    self.assertTrue(any(st == "error" for st, _ in self.reported_statuses))
                    # Poller stays alive (does NOT exit/crash-loop) while latched!
                    await asyncio.sleep(0.2)
                    self.assertFalse(task.done(), "Poller must stay alive while auth-latched to prevent respawn loops")

                    # Persisted latch KV must NOT contain plaintext password!
                    latch_raw = self.kv_store.get(email_mod.KV_AUTH_LATCH_KEY, "")
                    self.assertTrue(latch_raw)
                    self.assertNotIn("ExpiredPassword!1", latch_raw)

                    reqs_after_latch = self.ews_srv.total_requests

                    # Subsequent MCP / outbox / context calls MUST fail fast with ZERO network requests!
                    with self.assertRaises(email_mod.EmailAuthError):
                        await email_mod.tool_list_folders({})
                    with self.assertRaises(OutboxError) as ctx_out:
                        await email_mod.handle_outbox({
                            "action": "send",
                            "target": {"channelId": "alice@corp.example.com"},
                            "payload": {"text": "test"},
                        })
                    self.assertEqual(ctx_out.exception.disposition, "permanent")
                    self.assertEqual(self.ews_srv.total_requests, reqs_after_latch, "Latched runtime must make 0 mail-server calls")
                finally:
                    poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

                # 2) Simulated restart with same invalid password: loads KV latch -> 0 mail-server requests!
                email_mod.auth_latch.reset_for_tests()
                reqs_before_restart = self.ews_srv.total_requests
                with self.assertRaises(email_mod.EmailAuthError):
                    await email_mod.tool_list_folders({})
                self.assertEqual(self.ews_srv.total_requests, reqs_before_restart)

                # 3) User updates password -> credential fingerprint changes -> latch clears and resumes!
                self._set_config(password="CorpPass!2026", username="CORP\\bot")
                email_mod.auth_latch.reset_for_tests()
                fl = await email_mod.tool_list_folders({})
                self.assertGreaterEqual(len(fl["folders"]), 1)
                self.assertNotIn(email_mod.KV_AUTH_LATCH_KEY, self.kv_store)

        asyncio.run(_run())

    def test_review_regressions_get_item_errors_burst_paging_state_budget_html_head_and_keepalive_close(self):
        # 1) EWS HTML parser skips <head>/<title>/<noscript> cleanly (even without </head>)
        html_with_head = "<html><head><title>Secret Header Title</title><noscript>NoJS</noscript><body><p>Body Text</p></body></html>"
        extracted = ews._html_to_text(html_with_head)
        self.assertEqual(extracted, "Body Text")
        self.assertNotIn("Secret Header Title", extracted)
        self.assertNotIn("NoJS", extracted)

        # 1b) SOAP Fault detail extraction surfaces ResponseCode + direct <t:Violation> & <t:Value Name="Violation">
        bad_client = ews.EwsClient(self.ews_srv.ews_url, username="bot@corp.example.com", password="CorpPass!2026")
        try:
            with self.assertRaises(ews.EwsError) as fault_ctx:
                bad_client._soap_call(
                    '<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>'
                    '<t:AdditionalProperties><t:FieldURI FieldURI="message:InReplyTo"/></t:AdditionalProperties>'
                    '</m:ItemShape><m:ItemIds><t:ItemId Id="ITEM-1"/></m:ItemIds></m:GetItem>'
                )
            self.assertEqual(fault_ctx.exception.code, "ErrorSchemaValidation")
            self.assertTrue(fault_ctx.exception.permanent)
            self.assertIn("message:InReplyTo", str(fault_ctx.exception))

            # Also verify <t:Value Name="Violation"> variant parses cleanly
            val_fault_xml = (
                f'<s:Fault xmlns:s="{SOAP_NS}" xmlns:t="{T_NS}">'
                "<faultcode>a:ErrorSchemaValidation</faultcode>"
                "<faultstring>The request is invalid.</faultstring>"
                '<detail xmlns:e="http://schemas.microsoft.com/exchange/services/2006/errors">'
                "<e:ResponseCode>ErrorSchemaValidation</e:ResponseCode>"
                '<t:MessageXml><t:Value Name="Violation">Bad attr value</t:Value></t:MessageXml>'
                "</detail></s:Fault>"
            )
            val_code, val_msg = ews.EwsClient._format_fault_element(ET.fromstring(val_fault_xml))
            self.assertEqual(val_code, "ErrorSchemaValidation")
            self.assertIn("Bad attr value", val_msg)

            # 1c) HTTP 500 SOAP Fault with auth error codes MUST raise EwsAuthError (permanent=True)
            for auth_code in ("ErrorAccessDenied", "ErrorImpersonationDenied", "ErrorNonExistentMailbox"):
                self.ews_srv.soap_fault_code = auth_code
                with self.assertRaises(ews.EwsAuthError) as auth_fault_ctx:
                    bad_client.get_folder("INBOX")
                self.assertEqual(auth_fault_ctx.exception.code, auth_code)
                self.assertTrue(auth_fault_ctx.exception.permanent)
            self.ews_srv.soap_fault_code = None

            # 1d) HTTP 429/408 throttling/timeout MUST remain retryable (permanent=False), while HTTP 400 is permanent
            for retry_status in (429, 408):
                self.ews_srv.forced_http_status = retry_status
                with self.assertRaises(ews.EwsError) as retry_ctx:
                    bad_client.get_folder("INBOX")
                self.assertEqual(retry_ctx.exception.code, f"HTTP_{retry_status}")
                self.assertFalse(retry_ctx.exception.permanent, f"HTTP {retry_status} must be retryable")
            self.ews_srv.forced_http_status = 400
            with self.assertRaises(ews.EwsError) as bad_req_ctx:
                bad_client.get_folder("INBOX")
            self.assertTrue(bad_req_ctx.exception.permanent)
        finally:
            self.ews_srv.soap_fault_code = None
            self.ews_srv.forced_http_status = None
            bad_client.close()

        # 2) fetch_autodiscover_ews_url rejects plain HTTP / loopback at entry
        with self.assertRaises(ValueError):
            autodiscover.fetch_autodiscover_ews_url(
                "http://autodiscover.corp.example.com/autodiscover/autodiscover.xml",
                email_address="alice@corp.example.com",
                username="alice@corp.example.com",
                password="secret",
            )

        # 3) EmailStateStore stores compact EWS seen digests and preserves active threads under 28 KiB
        store = email_mod.EmailStateStore()
        store.ews_folder = "INBOX"
        store.ews_watermark_dt = "2026-12-22T02:00:00Z"
        for i in range(250):
            # Realistic 160-byte Exchange ItemId
            long_id = f"AAMkAGI2TG93AAA=_{i:04d}_" + ("Z" * 140)
            store.record_ews_seen(long_id)
        for i in range(40):
            store.record_thread(
                thread_id=f"email:active-thread-{i:03d}@corp.example.com",
                root_id=f"<active-thread-{i:03d}@corp.example.com>",
                message_id=f"<active-msg-{i:03d}@corp.example.com>",
                subject=f"Active thread #{i}",
                reply_to=f"user{i}@corp.example.com",
                ews_item_id=f"AAMkThread_{i:03d}_" + ("Q" * 100),
                folder="INBOX",
            )
        ser = store.serialize()
        self.assertLessEqual(len(ser.encode("utf-8")), email_mod.MAX_KV_STATE_BYTES)
        reloaded = email_mod.EmailStateStore()
        reloaded.load_from_json(ser)
        self.assertIsNotNone(reloaded.get_thread("email:active-thread-039@corp.example.com"))
        self.assertTrue(reloaded.has_ews_seen("AAMkAGI2TG93AAA=_0249_" + ("Z" * 140)))

        # 4) NtlmHttpClient closes keep-alive connection on oversized response NtlmError
        http_client = ntlm.NtlmHttpClient(self.ews_srv.ews_url)
        try:
            st, _, _ = http_client.request(
                "POST",
                b"<s:Envelope xmlns:s='http://schemas.xmlsoap.org/soap/envelope/'><s:Body><m:GetFolder xmlns:m='http://schemas.microsoft.com/exchange/services/2006/messages'/></s:Body></s:Envelope>",
                username="bot@corp.example.com",
                password="CorpPass!2026",
            )
            self.assertEqual(st, 200)
            self.assertTrue(http_client._authenticated_ntlm)
            self.ews_srv.oversized_body_size = 4096
            with self.assertRaises(ntlm.NtlmError):
                http_client.request(
                    "POST",
                    b"<ping/>",
                    username="bot@corp.example.com",
                    password="CorpPass!2026",
                    max_bytes=512,
                )
            self.assertIsNone(http_client._conn)
            self.assertFalse(http_client._authenticated_ntlm)
        finally:
            self.ews_srv.oversized_body_size = 0
            http_client.close()

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 5) Transient GetItem ErrorServerBusy must raise (NOT advance watermark or lose email!)
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="BASE-0",
                        subject="Baseline",
                        received_at="2026-12-22T01:00:00Z",
                        message_id="<base-0@corp.example.com>",
                    )
                )
                cfg = email_mod.load_active_config()
                poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg)

                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="BUSY-1",
                        subject="Important Alert",
                        received_at="2026-12-22T01:05:00Z",
                        message_id="<busy-1@corp.example.com>",
                    )
                )
                self.ews_srv.get_item_error_code = "ErrorServerBusy"
                with self.assertRaises(ews.EwsError):
                    await poller.sync_once_isolated(cfg)
                self.assertFalse(email_mod.state_store.has_ews_seen("BUSY-1"))
                self.assertEqual(email_mod.state_store.ews_watermark_dt, "2026-12-22T01:00:00Z")

                # ErrorAccessDenied in GetItem must raise EwsAuthError
                self.ews_srv.get_item_error_code = "ErrorAccessDenied"
                with self.assertRaises(ews.EwsAuthError):
                    await poller.sync_once_isolated(cfg)
                self.ews_srv.get_item_error_code = None

                # Once server recovers, BUSY-1 is ingested cleanly with zero loss!
                await poller.sync_once_isolated(cfg)
                self.assertEqual([e["event_id"] for e in self.pushed_events], ["<busy-1@corp.example.com>"])

                # 6) Burst >50 messages sharing exact same timestamp paginate via offset without stalling!
                self.pushed_events.clear()
                for idx in range(55):
                    self.ews_srv.add_message(
                        MockEwsMessage(
                            item_id=f"BURST-{idx:03d}",
                            subject=f"Burst #{idx}",
                            received_at="2026-12-22T01:10:00Z",
                            message_id=f"<burst-{idx:03d}@corp.example.com>",
                        )
                    )
                burst_client = email_mod.make_ews_client(cfg)
                try:
                    # Drain via the exact `while has_more` contract used by EwsPoller.run_loop.
                    rounds = 0
                    while True:
                        rounds += 1
                        more = await poller.sync_once_with_client(burst_client, cfg)
                        if not more or rounds >= 6:
                            break
                    self.assertFalse(more)
                    self.assertLessEqual(rounds, 4)
                    self.assertEqual(len(self.pushed_events), 55)

                    # Now add 3 MORE items at the exact same 01:10:00Z timestamp: page 1 (offset=0) has 50
                    # already-seen items, so sync_once_with_client MUST advance offset to page 2 and ingest all 3!
                    for extra in range(55, 58):
                        self.ews_srv.add_message(
                            MockEwsMessage(
                                item_id=f"BURST-{extra:03d}",
                                subject=f"Burst #{extra}",
                                received_at="2026-12-22T01:10:00Z",
                                message_id=f"<burst-{extra:03d}@corp.example.com>",
                            )
                        )
                    has_more_extra = await poller.sync_once_with_client(burst_client, cfg)
                    self.assertFalse(has_more_extra)
                    self.assertEqual(len(self.pushed_events), 58)
                finally:
                    burst_client.close()

                # 7) Running EwsPoller re-checks auth_latch tripped by outbox/MCP and makes 0 further calls
                email_mod.state_store.reset_for_tests()
                self.reported_statuses.clear()
                self._set_config(username="CORP\\bot")
                live_poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store, poll_interval_override_sec=0.05)
                task = live_poller.start(cfg_override=email_mod.load_active_config())
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(st == "ok" for st, _ in self.reported_statuses):
                        await asyncio.sleep(0.02)
                    self.assertTrue(any(st == "ok" for st, _ in self.reported_statuses))

                    # Trip auth_latch externally (simulating MCP / outbox auth failure)
                    await email_mod.auth_latch.trip(email_mod.conn, email_mod.load_active_config(), "external 401")
                    await asyncio.sleep(0.08)
                    reqs_snapshot = self.ews_srv.total_requests
                    await asyncio.sleep(0.2)
                    self.assertEqual(self.ews_srv.total_requests, reqs_snapshot, "Running poller must stop immediately when auth_latch trips")
                    self.assertEqual(self.reported_statuses[-1][0], "error")
                finally:
                    live_poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

        asyncio.run(_run())

    def test_ews_watch_folders_hierarchy_subfolders_exclusions_hot_reload_and_validation(self):
        # Build nested Exchange folder hierarchy including duplicate leaf names ("Archive") for disambiguation.
        self.ews_srv.custom_folders = {
            "F-INBOX": "Inbox-Localized",
            "F-ALERTS": "Alerts",
            "F-CRIT": "Critical",
            "F-NEWS": "Newsletters",
            "F-INBOX-ARCH": "Archive",
            "F-SEC": "Security",
            "F-SEC-ARCH": "Archive",
        }
        self.ews_srv.folder_parents = {
            "F-ALERTS": "F-INBOX",
            "F-CRIT": "F-ALERTS",
            "F-NEWS": "F-INBOX",
            "F-INBOX-ARCH": "F-INBOX",
            "F-SEC-ARCH": "F-SEC",
        }

        # Historical messages present BEFORE watching -> must NEVER flood on baseline!
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="HIST-INBOX",
                folder="F-INBOX",
                subject="Old Inbox Mail",
                received_at="2026-12-22T01:00:00Z",
                message_id="<hist-inbox@corp.example.com>",
            )
        )
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="HIST-SEC",
                folder="F-SEC",
                subject="Old Security Mail",
                received_at="2026-12-22T01:02:00Z",
                message_id="<hist-sec@corp.example.com>",
            )
        )
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="HIST-CRIT",
                folder="F-CRIT",
                subject="Old Critical Mail",
                received_at="2026-12-22T01:03:00Z",
                message_id="<hist-crit@corp.example.com>",
            )
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                cfg = email_mod.load_active_config()

                # 1) email_list_folders returns full hierarchical paths with canonical INBOX root
                fl = await email_mod.tool_list_folders({})
                paths = {f["path"] for f in fl["folders"]}
                self.assertIn("INBOX", paths)
                self.assertIn("INBOX/Alerts", paths)
                self.assertIn("INBOX/Alerts/Critical", paths)
                self.assertIn("INBOX/Archive", paths)
                self.assertIn("Security", paths)
                self.assertIn("Security/Archive", paths)

                # 2) email_get_watch_folders reports config defaults + availableFolders
                gw0 = await email_mod.tool_get_watch_folders({})
                self.assertEqual(gw0["source"], "config")
                self.assertEqual(gw0["effectiveFolders"], ["INBOX"])
                self.assertIn("availableFolders", gw0)
                self.assertGreaterEqual(len(gw0["availableFolders"]), 7)

                # 3) Input validation: unknown folder, ambiguous leaf name, invalid mode, empty folders, safety cap
                with self.assertRaises(ValueError) as ctx_unk:
                    await email_mod.tool_set_watch_folders({"mode": "add", "folders": ["NoSuchFolder"]})
                self.assertIn("not found", str(ctx_unk.exception).lower())
                self.assertIn("Security", str(ctx_unk.exception))

                with self.assertRaises(ValueError) as ctx_amb:
                    await email_mod.tool_set_watch_folders({"mode": "add", "folders": ["Archive"]})
                self.assertIn("Ambiguous", str(ctx_amb.exception))
                self.assertIn("INBOX/Archive", str(ctx_amb.exception))
                self.assertIn("Security/Archive", str(ctx_amb.exception))

                with self.assertRaises(ValueError):
                    await email_mod.tool_set_watch_folders({"mode": "invalid"})
                with self.assertRaises(ValueError):
                    await email_mod.tool_set_watch_folders({"mode": "replace", "folders": []})
                with self.assertRaises(ValueError):
                    await email_mod.tool_set_watch_folders({"mode": "remove", "folders": ["INBOX"]})

                # Exceeding MAX_WATCHED_FOLDERS (10) MUST be rejected with clear error
                for extra_i in range(12):
                    self.ews_srv.custom_folders[f"F-CAP-{extra_i}"] = f"Extra{extra_i:02d}"
                    self.ews_srv.folder_parents[f"F-CAP-{extra_i}"] = "F-INBOX"
                try:
                    with self.assertRaises(ValueError) as ctx_cap:
                        await email_mod.tool_set_watch_folders({"folders": ["INBOX"], "include_subfolders": True})
                    self.assertIn("safety limit", str(ctx_cap.exception).lower())
                finally:
                    for extra_i in range(12):
                        self.ews_srv.custom_folders.pop(f"F-CAP-{extra_i}", None)
                        self.ews_srv.folder_parents.pop(f"F-CAP-{extra_i}", None)

                # 4) Establish baseline on INBOX first, then add "Security" via MCP tool -> Security baselines with 0 flood!
                poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])

                res_add = await email_mod.tool_set_watch_folders({"mode": "add", "folders": ["Security"]})
                self.assertTrue(res_add["updated"])
                self.assertEqual(res_add["effectiveFolders"], ["INBOX", "Security"])
                self.assertIn(email_mod.KV_WATCH_RULES_KEY, self.kv_store)

                # First sync after adding Security establishes Security baseline (HIST-SEC NOT pushed!)
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])

                # New email in Security IS pushed with meta.folder == "Security", and context/read works!
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-SEC-1",
                        folder="F-SEC",
                        subject="Security Rule Match",
                        body="Auto-sorted into Security folder.",
                        received_at="2026-12-22T01:10:00Z",
                        message_id="<new-sec-1@corp.example.com>",
                    )
                )
                await poller.sync_once_isolated(cfg)
                self.assertEqual([e["event_id"] for e in self.pushed_events], ["<new-sec-1@corp.example.com>"])
                self.assertEqual(self.pushed_events[0]["meta"]["folder"], "Security")

                ctx_sec = await email_mod.handle_context({"threadId": "email:new-sec-1@corp.example.com", "limit": 5})
                self.assertEqual(len(ctx_sec["messages"]), 1)
                self.assertIn("Auto-sorted into Security folder", ctx_sec["messages"][0]["text"])

                # 5) Enable include_subfolders on INBOX excluding INBOX/Newsletters
                res_sub = await email_mod.tool_set_watch_folders({
                    "mode": "replace",
                    "folders": ["INBOX"],
                    "include_subfolders": True,
                    "exclude_folders": ["INBOX/Newsletters"],
                })
                self.assertEqual(
                    res_sub["effectiveFolders"],
                    ["INBOX", "INBOX/Alerts", "INBOX/Alerts/Critical", "INBOX/Archive"],
                )
                # Baseline newly added subfolders (HIST-CRIT NOT pushed!)
                self.pushed_events.clear()
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])

                # New email in INBOX/Alerts/Critical IS ingested; new email in excluded INBOX/Newsletters is NOT!
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-CRIT-1",
                        folder="F-CRIT",
                        subject="Critical Production Alert",
                        body="Disk usage 99%",
                        received_at="2026-12-22T01:15:00Z",
                        message_id="<new-crit-1@corp.example.com>",
                    )
                )
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-NEWS-1",
                        folder="F-NEWS",
                        subject="Weekly Digest",
                        body="Should be ignored",
                        received_at="2026-12-22T01:15:00Z",
                        message_id="<new-news-1@corp.example.com>",
                    )
                )
                await poller.sync_once_isolated(cfg)
                self.assertEqual([e["event_id"] for e in self.pushed_events], ["<new-crit-1@corp.example.com>"])
                self.assertEqual(self.pushed_events[0]["meta"]["folder"], "INBOX/Alerts/Critical")

                # 6) mode="remove" on an auto-expanded subfolder cleanly appends it to excludeFolders
                res_rm_sub = await email_mod.tool_set_watch_folders({
                    "mode": "remove",
                    "folders": ["INBOX/Archive"],
                })
                self.assertIn("INBOX/Archive", res_rm_sub["excludeFolders"])
                self.assertNotIn("INBOX/Archive", res_rm_sub["effectiveFolders"])

                # 7) Simulated restart preserves both watch rules and per-folder watermarks with 0 duplicate pushes
                email_mod.state_store._loaded = False
                email_mod.watch_rules_store._loaded = False
                self.pushed_events.clear()
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])
                gw_after_restart = await email_mod.tool_get_watch_folders({"include_available_folders": False})
                self.assertEqual(gw_after_restart["source"], "runtime_rule")
                self.assertTrue(gw_after_restart["includeSubfolders"])
                self.assertNotIn("availableFolders", gw_after_restart)

                # 8) Resilient missing-folder handling: deleting one watched folder does NOT break polling other folders!
                await email_mod.tool_set_watch_folders({"mode": "replace", "folders": ["INBOX", "Security"], "include_subfolders": False})
                self.ews_srv.custom_folders.pop("F-SEC", None)
                self.ews_srv.add_message(
                    MockEwsMessage(
                        item_id="NEW-INBOX-RESILIENT",
                        folder="F-INBOX",
                        subject="Still Delivered",
                        body="Inbox keeps working even if Security was deleted",
                        received_at="2026-12-22T01:20:00Z",
                        message_id="<resilient-inbox@corp.example.com>",
                    )
                )
                await poller.sync_once_isolated(cfg)
                self.assertEqual([e["event_id"] for e in self.pushed_events], ["<resilient-inbox@corp.example.com>"])
                self.ews_srv.custom_folders["F-SEC"] = "Security"

                # 9) Live EwsPoller hot-reload: wakes immediately from long sleep when AI changes watch rules!
                await email_mod.tool_set_watch_folders({"mode": "reset"})
                self.pushed_events.clear()
                self.reported_statuses.clear()
                live_poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store, poll_interval_override_sec=30.0)
                task = live_poller.start(cfg_override=cfg)
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(st == "ok" for st, _ in self.reported_statuses):
                        await asyncio.sleep(0.02)
                    self.assertIn("folder=INBOX", self.reported_statuses[-1][1])

                    # Add new email in Security, then hot-add Security via MCP tool while poller is sleeping 30s!
                    self.ews_srv.add_message(
                        MockEwsMessage(
                            item_id="NEW-SEC-HOT",
                            folder="F-SEC",
                            subject="Hot Reloaded Delivery",
                            body="Arrived right after hot-reload",
                            received_at="2026-12-22T01:25:00Z",
                            message_id="<hot-sec@corp.example.com>",
                        )
                    )
                    t0 = time.monotonic()
                    await email_mod.tool_set_watch_folders({"mode": "add", "folders": ["Security"]})
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(
                        e["event_id"] == "<hot-sec@corp.example.com>" for e in self.pushed_events
                    ):
                        await asyncio.sleep(0.03)
                    elapsed = time.monotonic() - t0
                    self.assertLess(elapsed, 4.0, "Hot reload must wake sleeping EwsPoller immediately")
                    self.assertTrue(any(e["event_id"] == "<hot-sec@corp.example.com>" for e in self.pushed_events))
                    self.assertIn("folders=INBOX, Security", self.reported_statuses[-1][1])
                finally:
                    live_poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

                # 10) mode="reset" clears KV override and reverts to config default (0 SOAP calls when includeSubfolders=False!)
                self.ews_srv.soap_ops.clear()
                res_reset = await email_mod.tool_set_watch_folders({"mode": "reset"})
                self.assertEqual(res_reset["source"], "config")
                self.assertEqual(res_reset["effectiveFolders"], ["INBOX"])
                self.assertNotIn(email_mod.KV_WATCH_RULES_KEY, self.kv_store)
                self.assertEqual(self.ews_srv.soap_ops, [], "reset with default includeSubfolders=False must make 0 EWS calls")

        asyncio.run(_run())

    def test_watch_folders_review_regressions_pagination_concurrency_cache_exclusions_and_case_cursor(self):
        self.ews_srv.custom_folders = {
            "F-INBOX": "Inbox-Localized",
            "F-ALERTS": "Alerts",
            "F-CRIT": "Critical",
            "F-CRIT-P0": "P0",
            "F-INFO": "Info",
            "F-SEC": "Security",
        }
        self.ews_srv.folder_parents = {
            "F-ALERTS": "F-INBOX",
            "F-CRIT": "F-ALERTS",
            "F-CRIT-P0": "F-CRIT",
            "F-INFO": "F-ALERTS",
        }
        # Major #2: Paginated FindFolder where page 1 contains ONLY non-mail folders (Calendar/Contacts/Tasks).
        self.ews_srv.non_mail_folders = [
            ("CalendarFolder", "F-CAL", "Calendar"),
            ("ContactsFolder", "F-CONT", "Contacts"),
            ("TasksFolder", "F-TASK", "Tasks"),
        ]
        self.ews_srv.find_folder_page_size = 3

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 1) Major #2: Paginated FindFolder traverses past non-mail-only page without duplicates or truncation
                fl = await email_mod.tool_list_folders({})
                paths = [f["path"] for f in fl["folders"]]
                self.assertEqual(len(paths), len(set(paths)), f"Duplicate folders returned: {paths}")
                self.assertIn("INBOX", paths)
                self.assertIn("INBOX/Alerts/Critical/P0", paths)
                self.assertIn("Security", paths)
                self.assertNotIn("Calendar", paths)
                self.ews_srv.find_folder_page_size = 200
                self.ews_srv.non_mail_folders = []

                # 2) Major #3: Concurrent mode="add" calls serialize cleanly without dropping either update
                await asyncio.gather(
                    email_mod.tool_set_watch_folders({"mode": "add", "folders": ["Security"]}),
                    email_mod.tool_set_watch_folders({"mode": "add", "folders": ["INBOX/Alerts"]}),
                )
                gw_conc = await email_mod.tool_get_watch_folders({"include_available_folders": False})
                self.assertEqual(set(gw_conc["folders"]), {"INBOX", "Security", "INBOX/Alerts"})

                # 3) Major #6 + Minor #9: Re-including child under excluded ancestor + null-coalescing camelCase fallback
                await email_mod.tool_set_watch_folders({
                    "mode": "replace",
                    "folders": ["INBOX"],
                    "include_subfolders": None,
                    "includeSubfolders": True,
                    "exclude_folders": None,
                    "excludeFolders": ["INBOX/Alerts"],
                })
                res_reinc = await email_mod.tool_set_watch_folders({
                    "mode": "add",
                    "folders": ["INBOX/Alerts/Critical"],
                })
                self.assertIn("INBOX/Alerts/Critical", res_reinc["effectiveFolders"])
                self.assertIn("INBOX/Alerts/Critical/P0", res_reinc["effectiveFolders"])
                self.assertNotIn("INBOX/Alerts", res_reinc["effectiveFolders"])
                self.assertNotIn("INBOX/Alerts/Info", res_reinc["effectiveFolders"])

                # 4) Major #7: Canonicalizing config cur_folders ("Alerts" -> "INBOX/Alerts") & exclude_folders cap
                await email_mod.tool_set_watch_folders({"mode": "reset"})
                self._set_config(folder="INBOX, Alerts")
                res_dup = await email_mod.tool_set_watch_folders({"mode": "add", "folders": ["INBOX/Alerts"]})
                self.assertEqual(res_dup["folders"], ["INBOX", "INBOX/Alerts"])
                res_rem = await email_mod.tool_set_watch_folders({"mode": "remove", "folders": ["INBOX/Alerts"]})
                self.assertEqual(res_rem["folders"], ["INBOX"])

                with self.assertRaises(ValueError) as ctx_excap:
                    await email_mod.tool_set_watch_folders({
                        "mode": "replace",
                        "folders": ["INBOX"],
                        "exclude_folders": [f"ExFolder{i}" for i in range(email_mod.MAX_EXCLUDED_FOLDERS + 1)],
                    })
                self.assertIn(str(email_mod.MAX_EXCLUDED_FOLDERS), str(ctx_excap.exception))
                self._set_config(folder="INBOX")

                # 5) Minor #10: Case-insensitive EWS cursor ("security" vs "Security") keeps watermark without reset
                await email_mod.state_store.ensure_loaded(email_mod.conn)
                email_mod.state_store.set_ews_cursor("security", "2026-12-22T01:00:00Z")
                self.assertEqual(email_mod.state_store.get_ews_cursor("Security"), "2026-12-22T01:00:00Z")

                # 6) Major #5: Single-folder stale FolderId cache invalidated on ErrorFolderNotFound -> recovers on same client!
                await email_mod.tool_set_watch_folders({"mode": "replace", "folders": ["Security"], "include_subfolders": False})
                cfg = email_mod.load_active_config()
                client = email_mod.make_ews_client(cfg)
                poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store)
                try:
                    # First sync populates client._folder_id_cache["security"] = "F-SEC"
                    await poller.sync_once_with_client(client, cfg)
                    # Recreate "Security" under a brand-new FolderId F-SEC-V2
                    self.ews_srv.custom_folders.pop("F-SEC")
                    self.ews_srv.custom_folders["F-SEC-V2"] = "Security"
                    self.ews_srv.add_message(
                        MockEwsMessage(
                            item_id="SEC-V2-MSG",
                            folder="F-SEC-V2",
                            subject="Recreated Security Folder",
                            body="Delivered after FolderId refresh",
                            received_at="2026-12-22T02:35:00Z",
                            message_id="<sec-v2@corp.example.com>",
                        )
                    )
                    # First poll hits ErrorFolderNotFound AND invalidates stale F-SEC from client cache
                    with self.assertRaises(ews.EwsError) as ctx_nf:
                        await poller.sync_once_with_client(client, cfg)
                    self.assertEqual(ctx_nf.exception.code, "ErrorFolderNotFound")
                    # Next poll on the EXACT SAME client resolves F-SEC-V2 and delivers the new email!
                    self.pushed_events.clear()
                    await poller.sync_once_with_client(client, cfg)
                    self.assertEqual([e["event_id"] for e in self.pushed_events], ["<sec-v2@corp.example.com>"])

                    # Blocker #1 (EWS): replying preserves entry["folder"] == "Security"
                    await email_mod.handle_outbox({
                        "action": "reply",
                        "bot": {"id": "bot1", "name": "OpsBot"},
                        "target": {"threadId": "email:sec-v2@corp.example.com", "channelId": "alice@corp.example.com"},
                        "payload": {"text": "Acknowledged!"},
                    })
                    th = email_mod.state_store.get_thread("email:sec-v2@corp.example.com")
                    assert th is not None
                    self.assertEqual(th.get("folder"), "Security")
                finally:
                    client.close()

        asyncio.run(_run())

    def test_wave1_ews_regressions_display_to_threading_cursor_retry_after_and_autodiscover_boundary(self):
        # 1) EMAIL-01: EWS FindItem returning <t:DisplayTo> (without <t:ToRecipients>) populates "to"
        self.ews_srv.add_message(
            MockEwsMessage(
                item_id="ITEM-DISP",
                subject="DisplayTo Search Check",
                body="Checking DisplayTo parsing",
                from_name="Sender",
                from_addr="sender@corp.example.com",
                to_addrs=["Alice", "Bob"],
                received_at="2026-12-22T02:00:00Z",
                message_id="<disp-1@corp.example.com>",
            )
        )

        # 2) EMAIL-03: Real validate_discovered_https_url enforces domain boundary & hosted Exchange redirects
        evil_xml = (
            b'<?xml version="1.0" encoding="utf-8"?>'
            b'<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">'
            b'<Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">'
            b"<Account><Protocol><Type>EXPR</Type><EwsUrl>https://evil.example.net/EWS/Exchange.asmx</EwsUrl></Protocol></Account>"
            b"</Response></Autodiscover>"
        )
        redirect_hosted_xml = (
            b'<?xml version="1.0" encoding="utf-8"?>'
            b'<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">'
            b'<Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">'
            b"<Account><Action>redirectUrl</Action>"
            b"<RedirectUrl>https://autodiscover-s.outlook.com/autodiscover/autodiscover.xml</RedirectUrl>"
            b"</Account></Response></Autodiscover>"
        )
        hosted_ews_xml = (
            b'<?xml version="1.0" encoding="utf-8"?>'
            b'<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">'
            b'<Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">'
            b"<Account><Protocol><Type>EXPR</Type><EwsUrl>https://outlook.office365.com/EWS/Exchange.asmx</EwsUrl></Protocol></Account>"
            b"</Response></Autodiscover>"
        )
        with patch.object(autodiscover, "_host_resolves_to_blocked_ip", return_value=False):
            # 2a) Third-party EwsUrl rejected by real validate_discovered_https_url
            with patch.object(autodiscover.NtlmHttpClient, "request", return_value=(200, {}, evil_xml)):
                with self.assertRaises(ValueError):
                    autodiscover.fetch_autodiscover_ews_url(
                        "https://autodiscover.corp.example.com/autodiscover/autodiscover.xml",
                        email_address="alice@corp.example.com",
                        username="alice@corp.example.com",
                        password="secret",
                    )

            # 2b) Hosted Exchange XML <RedirectUrl> to autodiscover-s.outlook.com is followed cleanly!
            requested_hosts: List[str] = []

            def _fake_redirect_req(self_client: Any, *args: Any, **kwargs: Any) -> Tuple[int, Dict[str, str], bytes]:
                requested_hosts.append(self_client.hostname)
                if len(requested_hosts) == 1:
                    return 200, {}, redirect_hosted_xml
                return 200, {}, hosted_ews_xml

            with patch.object(autodiscover.NtlmHttpClient, "request", autospec=True, side_effect=_fake_redirect_req):
                resolved = autodiscover.fetch_autodiscover_ews_url(
                    "https://autodiscover.corp.example.com/autodiscover/autodiscover.xml",
                    email_address="alice@corp.example.com",
                    username="alice@corp.example.com",
                    password="secret",
                )
            self.assertEqual(resolved, "https://outlook.office365.com/EWS/Exchange.asmx")
            self.assertEqual(requested_hosts, ["autodiscover.corp.example.com", "autodiscover-s.outlook.com"])

            # 2c) Hosted Exchange HTTP 302 redirect is accepted, while third-party HTTP 302 is rejected!
            requested_hosts.clear()

            def _fake_302_hosted(self_client: Any, *args: Any, **kwargs: Any) -> Tuple[int, Dict[str, str], bytes]:
                requested_hosts.append(self_client.hostname)
                if len(requested_hosts) == 1:
                    return 302, {"location": "https://autodiscover-s.outlook.com/autodiscover/autodiscover.xml"}, b""
                return 200, {}, hosted_ews_xml

            with patch.object(autodiscover.NtlmHttpClient, "request", autospec=True, side_effect=_fake_302_hosted):
                resolved_302 = autodiscover.fetch_autodiscover_ews_url(
                    "https://autodiscover.corp.example.com/autodiscover/autodiscover.xml",
                    email_address="alice@corp.example.com",
                    username="alice@corp.example.com",
                    password="secret",
                )
            self.assertEqual(resolved_302, "https://outlook.office365.com/EWS/Exchange.asmx")
            self.assertEqual(requested_hosts, ["autodiscover.corp.example.com", "autodiscover-s.outlook.com"])

            with patch.object(
                autodiscover.NtlmHttpClient,
                "request",
                return_value=(302, {"location": "https://evil.example.net/autodiscover/autodiscover.xml"}, b""),
            ):
                with self.assertRaises(ValueError):
                    autodiscover.fetch_autodiscover_ews_url(
                        "https://autodiscover.corp.example.com/autodiscover/autodiscover.xml",
                        email_address="alice@corp.example.com",
                        username="alice@corp.example.com",
                        password="secret",
                    )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                self.ews_srv.find_item_display_to_only = True
                try:
                    sr = await email_mod.tool_search_emails({"subject": "DisplayTo Search Check"})
                    self.assertEqual(len(sr["messages"]), 1)
                    self.assertEqual(sr["messages"][0]["to"], ["Alice", "Bob"])
                finally:
                    self.ews_srv.find_item_display_to_only = False

                # 3) EMAIL-02: Consecutive EWS replies preserve real inbound InternetMessageId threading
                email_mod.state_store.load_from_json(None)
                email_mod.state_store.record_thread(
                    thread_id="email:disp-1@corp.example.com",
                    root_id="<disp-1@corp.example.com>",
                    message_id="<disp-1@corp.example.com>",
                    references=["<disp-1@corp.example.com>"],
                    subject="DisplayTo Search Check",
                    reply_to="sender@corp.example.com",
                    ews_item_id="ITEM-DISP",
                    folder="INBOX",
                )
                self.ews_srv.sent_create_items.clear()
                mid1 = await email_mod.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot1", "name": "OpsBot"},
                    "target": {"threadId": "email:disp-1@corp.example.com", "channelId": "sender@corp.example.com"},
                    "payload": {"text": "First reply"},
                })
                assert mid1 is not None
                self.assertTrue(email_mod.state_store.has_sent_message_id(mid1))
                th_after_1 = email_mod.state_store.get_thread("email:disp-1@corp.example.com")
                assert th_after_1 is not None
                self.assertEqual(th_after_1.get("lastMessageId"), "<disp-1@corp.example.com>")
                self.assertNotIn(mid1, th_after_1.get("references", []))

                mid2 = await email_mod.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot1", "name": "OpsBot"},
                    "target": {"threadId": "email:disp-1@corp.example.com", "channelId": "sender@corp.example.com"},
                    "payload": {"text": "Second consecutive reply"},
                })
                assert mid2 is not None
                self.assertEqual(len(self.ews_srv.sent_create_items), 2)
                self.assertEqual(self.ews_srv.sent_create_items[1]["in_reply_to"], "<disp-1@corp.example.com>")
                self.assertNotIn(mid1, self.ews_srv.sent_create_items[1]["references"])

                # 4) EMAIL-06: EWS 429 & 503 Retry-After forwarded onto OutboxError.retry_after_sec
                for status_code, ra_val in ((429, "12"), (503, "7")):
                    self.ews_srv.forced_http_status = status_code
                    self.ews_srv.forced_http_headers = {"Retry-After": ra_val}
                    try:
                        with self.assertRaises(OutboxError) as ctx_ra:
                            await email_mod.handle_outbox({
                                "action": "send",
                                "target": {"channelId": "sender@corp.example.com"},
                                "payload": {"text": "throttled"},
                            })
                        self.assertEqual(ctx_ra.exception.disposition, "retryable")
                        self.assertEqual(ctx_ra.exception.retry_after_sec, int(ra_val))
                    finally:
                        self.ews_srv.forced_http_status = None
                        self.ews_srv.forced_http_headers = {}

                # 5) EMAIL-05 (EWS): Mid-batch push_event failure still persists cursor progress for item #1
                email_mod.state_store.reset_for_tests()
                self.kv_store.clear()
                self.pushed_events.clear()
                cfg = email_mod.load_active_config()
                poller = email_mod.EwsPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg)  # baseline at 02:00:00Z

                for idx, ts in ((1, "2026-12-22T02:01:00Z"), (2, "2026-12-22T02:02:00Z"), (3, "2026-12-22T02:03:00Z")):
                    self.ews_srv.add_message(
                        MockEwsMessage(
                            item_id=f"PARTIAL-{idx}",
                            subject=f"Partial {idx}",
                            body=f"Body {idx}",
                            received_at=ts,
                            message_id=f"<partial-{idx}@corp.example.com>",
                        )
                    )

                call_count = {"n": 0}

                async def flaky_push(**kwargs: Any) -> Dict[str, Any]:
                    call_count["n"] += 1
                    if call_count["n"] == 2:
                        raise RuntimeError("transient push failure on item 2")
                    self.pushed_events.append(kwargs)
                    return {"results": [{"status": "accepted"}]}

                with patch.object(email_mod.conn, "push_event", new=AsyncMock(side_effect=flaky_push)):
                    with self.assertRaises(RuntimeError):
                        await poller.sync_once_isolated(cfg)

                self.assertEqual([e["event_id"] for e in self.pushed_events], ["<partial-1@corp.example.com>"])
                self.assertTrue(email_mod.state_store.has_ews_seen("PARTIAL-1"))
                self.assertFalse(email_mod.state_store.has_ews_seen("PARTIAL-2"))
                self.assertEqual(email_mod.state_store.ews_watermark_dt, "2026-12-22T02:01:00Z")
                saved_raw = self.kv_store.get(email_mod.KV_STATE_KEY, "")
                self.assertIn("2026-12-22T02:01:00Z", saved_raw)

                # Recovery poll ingests #2 and #3 without duplicating #1!
                await poller.sync_once_isolated(cfg)
                self.assertEqual(
                    [e["event_id"] for e in self.pushed_events],
                    ["<partial-1@corp.example.com>", "<partial-2@corp.example.com>", "<partial-3@corp.example.com>"],
                )

                # 6) EwsPoller.run_loop respects EwsError.retry_after_sec on HTTP 429 (capped at 300s)
                #    and does NOT increment consecutive_net_errors / trigger endpoint invalidation ("rediscover")!
                sleeps: List[float] = []

                async def _fake_wait(
                    _async_stop: Any,
                    _async_wake: Any,
                    _stop_ev: Any,
                    timeout_sec: float,
                ) -> str:
                    sleeps.append(timeout_sec)
                    if len(sleeps) == 2:
                        self.ews_srv.forced_http_headers = {"Retry-After": "999"}
                    if len(sleeps) >= 3:
                        return "stop"
                    return "timeout"

                self.ews_srv.forced_http_status = 429
                self.ews_srv.forced_http_headers = {"Retry-After": "17"}
                poller_429 = email_mod.EwsPoller(email_mod.conn, email_mod.state_store)
                try:
                    with patch.object(email_mod, "_wait_stop_or_wake", side_effect=_fake_wait):
                        outcome = await poller_429.run_loop(
                            cfg_override=cfg,
                            max_consecutive_net_errors=2,
                        )
                    self.assertEqual(outcome, "stopped", "HTTP 429 must not trigger endpoint rediscover")
                    self.assertEqual(sleeps, [17.0, 17.0, 300.0])
                finally:
                    self.ews_srv.forced_http_status = None
                    self.ews_srv.forced_http_headers = {}

        asyncio.run(_run())


    def test_transient_401_cooldown_recovery_updated_at_unlock_cooldown_probe_and_ntlm_cookies(self):
        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 1) NTLM L7 Set-Cookie affinity is forwarded on Type 3 and keep-alive reuse, then cleared on close()
                self.ews_srv.type2_set_cookie = "BIGipServerEWS=node21; Path=/; HttpOnly"
                self.ews_srv.seen_cookies.clear()
                self._set_config(password="CorpPass!2026", username="CORP\\bot")
                c_cookie = email_mod.make_ews_client(email_mod.load_active_config())
                try:
                    c_cookie.get_folder("INBOX")
                    c_cookie.get_folder("INBOX")
                    self.assertGreaterEqual(len(self.ews_srv.seen_cookies), 2)
                    self.assertTrue(all("BIGipServerEWS=node21" in ck for ck in self.ews_srv.seen_cookies))
                finally:
                    c_cookie.close()
                    self.ews_srv.type2_set_cookie = None

                # 2) Transient single 401 on an already-authenticated EwsPoller recovers without latching!
                email_mod.auth_latch.reset_for_tests()
                self.kv_store.clear()
                self.reported_statuses.clear()
                poller = email_mod.MailRuntimePoller(
                    email_mod.conn,
                    email_mod.state_store,
                    poll_interval_override_sec=0.05,
                    auth_retry_cooldown_sec=0.08,
                )
                task = poller.start()
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(st == "ok" for st, _ in self.reported_statuses):
                        await asyncio.sleep(0.03)
                    self.assertTrue(any(st == "ok" for st, _ in self.reported_statuses))
                    self.assertTrue(email_mod.auth_latch.has_succeeded_for(email_mod.load_active_config()))

                    # Inject strictly ONE transient NTLM Type 3 401
                    self.reported_statuses.clear()
                    self.ews_srv.inject_ntlm_401_count = 1
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not (
                        any(st == "degraded" for st, _ in self.reported_statuses)
                        and any(st == "ok" for st, _ in self.reported_statuses)
                    ):
                        await asyncio.sleep(0.03)
                    self.assertTrue(any(st == "degraded" for st, _ in self.reported_statuses))
                    self.assertTrue(any(st == "ok" for st, _ in self.reported_statuses))
                    self.assertFalse(any(st == "error" for st, _ in self.reported_statuses))
                    self.assertNotIn(email_mod.KV_AUTH_LATCH_KEY, self.kv_store)

                    # Inject TWO consecutive 401s -> MUST latch on 2nd strike and surface real detail in status!
                    self.reported_statuses.clear()
                    self.ews_srv.inject_ntlm_401_count = 2
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(st == "error" for st, _ in self.reported_statuses):
                        await asyncio.sleep(0.03)
                    err_msgs = [msg for st, msg in self.reported_statuses if st == "error"]
                    self.assertTrue(err_msgs, "2 consecutive 401s must trip auth_latch")
                    self.assertIn("HTTP 401 authentication failed (NTLMv2)", err_msgs[-1])
                    latch_data = json.loads(self.kv_store[email_mod.KV_AUTH_LATCH_KEY])
                    self.assertEqual(latch_data["v"], 2)
                finally:
                    self.ews_srv.inject_ntlm_401_count = 0
                    poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

                # 3) Edit & Save with SAME valid password (`YCP_CONFIG_UPDATED_AT` changes) immediately unlocks!
                base_cfg = email_mod.load_active_config()
                with patch.dict(os.environ, {"YCP_CONFIG_UPDATED_AT": "1700000000000"}):
                    email_mod.auth_latch.reset_for_tests()
                    await email_mod.auth_latch.trip(email_mod.conn, base_cfg, "HTTP 401 authentication failed (NTLMv2)")
                    # Same updatedAt -> stays latched (0 requests)
                    email_mod.auth_latch.reset_for_tests()
                    reqs_before = self.ews_srv.total_requests
                    with self.assertRaises(email_mod.EmailAuthError):
                        await email_mod.tool_list_folders({})
                    self.assertEqual(self.ews_srv.total_requests, reqs_before)

                # Invalid, negative, zero, non-ASCII digit, or older timestamps MUST NOT unlock!
                for bad_ts in ("invalid", "-1", "0", "1699999999999", "١٧٠٠٠٠٠٠٠٥٠٠٠"):
                    with patch.dict(os.environ, {"YCP_CONFIG_UPDATED_AT": bad_ts}):
                        email_mod.auth_latch.reset_for_tests()
                        reqs_before = self.ews_srv.total_requests
                        with self.assertRaises(email_mod.EmailAuthError):
                            await email_mod.tool_list_folders({})
                        self.assertEqual(self.ews_srv.total_requests, reqs_before, f"bad ts {bad_ts!r} must stay latched")

                # Strictly newer updatedAt (same password!) -> clears latch and succeeds!
                with patch.dict(os.environ, {"YCP_CONFIG_UPDATED_AT": "1700000005000"}):
                    email_mod.auth_latch.reset_for_tests()
                    fl = await email_mod.tool_list_folders({})
                    self.assertGreaterEqual(len(fl["folders"]), 1)
                    self.assertNotIn(email_mod.KV_AUTH_LATCH_KEY, self.kv_store)

                # Legacy v1 latch row (no updatedAt): older OR same-second timestamps stay latched; next whole second unlocks!
                now_sec = int(time.time())
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 1, "fp": email_mod.credential_fingerprint(base_cfg), "detail": "legacy 401", "at": now_sec}
                )
                for stay_ts in (str((now_sec - 10) * 1000), str(now_sec * 1000 + 800)):
                    with patch.dict(os.environ, {"YCP_CONFIG_UPDATED_AT": stay_ts}):
                        email_mod.auth_latch.reset_for_tests()
                        with self.assertRaises(email_mod.EmailAuthError):
                            await email_mod.tool_list_folders({})
                with patch.dict(os.environ, {"YCP_CONFIG_UPDATED_AT": str((now_sec + 1) * 1000)}):
                    email_mod.auth_latch.reset_for_tests()
                    fl = await email_mod.tool_list_folders({})
                    self.assertGreaterEqual(len(fl["folders"]), 1)
                    self.assertNotIn(email_mod.KV_AUTH_LATCH_KEY, self.kv_store)

                # 4) Cooldown recovery probe after >= 30 min on manual restart/reconnect:
                # 4a) If still failing -> strictly 1 probe and immediately re-latches with fresh timestamp!
                old_ts = int(time.time()) - 2000
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 2, "fp": email_mod.credential_fingerprint(base_cfg), "detail": "stale 401", "at": old_ts}
                )
                email_mod.auth_latch.reset_for_tests()
                self.ews_srv.inject_ntlm_401_count = 1
                with self.assertRaises(ews.EwsAuthError):
                    await email_mod.tool_list_folders({})
                self.assertTrue(email_mod.auth_latch.is_latched_for(base_cfg))
                re_latched = json.loads(self.kv_store[email_mod.KV_AUTH_LATCH_KEY])
                self.assertGreater(re_latched["at"], old_ts + 1000)

                # 4b) If valid again after >= 30 min -> try_cooldown_unlatch_on_reconnect unlocks & clears KV on success!
                email_mod.auth_latch._latched_at = old_ts
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 2, "fp": email_mod.credential_fingerprint(base_cfg), "detail": "stale 401", "at": old_ts}
                )
                self.ews_srv.inject_ntlm_401_count = 0
                should_restart = await email_mod.auth_latch.try_cooldown_unlatch_on_reconnect(email_mod.conn, base_cfg)
                self.assertTrue(should_restart)
                fl2 = await email_mod.tool_list_folders({})
                self.assertGreaterEqual(len(fl2["folders"]), 1)
                self.assertNotIn(email_mod.KV_AUTH_LATCH_KEY, self.kv_store)

        asyncio.run(_run())

    def test_auth_latch_concurrency_keepalive_isolation_on_ready_and_ntlm_cookie_hardening(self):
        # 1) NTLM cookie parser & header merger hardening: deletion, control chars, caps, mixed-case Cookie, close() reset
        self.assertIsNone(ntlm._parse_set_cookie_header("bad\x07name=val"))
        self.assertIsNone(ntlm._parse_set_cookie_header("ok=bad\x1fval"))
        self.assertIsNone(ntlm._parse_set_cookie_header("ok=bad\x7fval"))
        self.assertIsNone(ntlm._parse_set_cookie_header("ok=" + ("x" * (ntlm.MAX_SINGLE_COOKIE_BYTES + 10))))
        self.assertEqual(ntlm._parse_set_cookie_header("A=1; Max-Age=0"), ("A", None))
        self.assertEqual(ntlm._parse_set_cookie_header("A=1; Max-Age=-5"), ("A", None))
        self.assertEqual(
            ntlm._parse_set_cookie_header("A=1; Expires=Thu, 01 Jan 1970 00:00:00 GMT"),
            ("A", None),
        )
        # Max-Age > 0 overrides past Expires per RFC 6265
        self.assertEqual(
            ntlm._parse_set_cookie_header("A=1; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=600"),
            ("A", "1"),
        )
        # Mixed-case duplicate Cookie keys are both popped and merged without mutating caller dict
        orig_hdrs = {"Cookie": "caller1=a", "cookie": "caller2=b; BIGip=old"}
        hdrs_copy = dict(orig_hdrs)
        ntlm._apply_cookie_header(hdrs_copy, {"BIGip": "new21", "extra": "ok"})
        cookie_keys = [k for k in hdrs_copy if k.lower() == "cookie"]
        self.assertEqual(cookie_keys, ["Cookie"])
        self.assertIn("caller1=a", hdrs_copy["Cookie"])
        self.assertIn("caller2=b", hdrs_copy["Cookie"])
        self.assertIn("BIGip=new21", hdrs_copy["Cookie"])
        self.assertIn("extra=ok", hdrs_copy["Cookie"])
        self.assertEqual(orig_hdrs, {"Cookie": "caller1=a", "cookie": "caller2=b; BIGip=old"})

        # Live NTLM HTTP cookie lifecycle: multi Set-Cookie, Max-Age=0 deletion, cap enforcement, clear on close()
        self.ews_srv.type2_set_cookies = [
            "BIGip=node21; Path=/",
            "SessionA=alpha; HttpOnly",
            "Bad\x0bName=ignored",
        ]
        self.ews_srv.resp_set_cookies = []
        self.ews_srv.seen_cookies.clear()
        self._set_config(password="CorpPass!2026", username="CORP\\bot")
        cli = email_mod.make_ews_client(email_mod.load_active_config())
        try:
            cli.get_folder("INBOX")
            self.assertTrue(cli.consume_fresh_auth_flag(), "First NTLM handshake must report fresh_auth=True")
            self.assertTrue(any("BIGip=node21" in c and "SessionA=alpha" in c for c in self.ews_srv.seen_cookies))

            # Server deletes SessionA via Max-Age=0 on keep-alive response; next request must not send SessionA!
            self.ews_srv.resp_set_cookies = ["SessionA=; Max-Age=0; Path=/"]
            cli.get_folder("INBOX")
            self.assertFalse(cli.consume_fresh_auth_flag(), "Keep-alive reuse must report fresh_auth=False")
            self.ews_srv.resp_set_cookies = []
            self.ews_srv.seen_cookies.clear()
            cli.get_folder("INBOX")
            self.assertEqual(len(self.ews_srv.seen_cookies), 1)
            self.assertIn("BIGip=node21", self.ews_srv.seen_cookies[0])
            self.assertNotIn("SessionA", self.ews_srv.seen_cookies[0])

            # Cap enforcement: rotating > MAX_SESSION_COOKIES never exceeds count or byte limits
            self.ews_srv.resp_set_cookies = [f"LB{i:02d}={'v' * 200}" for i in range(45)]
            cli.get_folder("INBOX")
            self.assertLessEqual(len(cli._http._session_cookies), ntlm.MAX_SESSION_COOKIES)
            self.assertLessEqual(ntlm._cookie_header_size(cli._http._session_cookies), ntlm.MAX_COOKIE_HEADER_BYTES)

            # close() clears session cookies so fresh reconnect does not leak stale affinity cookies
            cli.close()
            self.assertEqual(cli._http._session_cookies, {})
        finally:
            self.ews_srv.type2_set_cookies = []
            self.ews_srv.resp_set_cookies = []
            cli.close()

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                base_cfg = email_mod.load_active_config()

                # 2) Keep-alive tick (`fresh_auth=False`) MUST NOT reset a pending strike or erase a tripped latch,
                #    and IMAP fresh success MUST NOT clear an SMTP auth strike!
                email_mod.auth_latch.reset_for_tests()
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=True, service="ews")
                tripped_1 = await email_mod.auth_latch.record_runtime_auth_failure(
                    email_mod.conn, base_cfg, "HTTP 401", service="ews", cooldown_sec=10.0
                )
                self.assertFalse(tripped_1)
                self.assertTrue(email_mod.auth_latch.has_pending_auth_strike(base_cfg, service="ews"))

                # Keep-alive tick must NOT reset strike-1!
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=False, service="ews")
                self.assertTrue(email_mod.auth_latch.has_pending_auth_strike(base_cfg, service="ews"))

                # Second failure trips latch; subsequent keep-alive or even fresh mark_auth_ok MUST NOT clear it!
                tripped_2 = await email_mod.auth_latch.record_runtime_auth_failure(
                    email_mod.conn, base_cfg, "HTTP 401", service="ews", cooldown_sec=10.0
                )
                self.assertTrue(tripped_2)
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=False, service="ews")
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=True, service="ews")
                self.assertTrue(email_mod.auth_latch.is_latched_for(base_cfg))

                # Cross-service strike isolation: IMAP login cannot reset SMTP strike-1
                email_mod.auth_latch.reset_for_tests()
                self.kv_store.clear()
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=True, service="imap")
                self.assertFalse(
                    await email_mod.auth_latch.record_runtime_auth_failure(
                        email_mod.conn, base_cfg, "SMTP 535", service="smtp", cooldown_sec=0.05
                    )
                )
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=True, service="imap")
                self.assertTrue(email_mod.auth_latch.has_pending_auth_strike(base_cfg, service="smtp"))
                self.assertTrue(
                    await email_mod.auth_latch.record_runtime_auth_failure(
                        email_mod.conn, base_cfg, "SMTP 535", service="smtp", cooldown_sec=0.05
                    ),
                    "2nd SMTP auth failure must trip latch even after IMAP fresh login",
                )

                # 3) Single-flight concurrency gate during `_pending_cooldown_probe`:
                #    4 concurrent MCP calls -> strictly 1 reaches AD, other 3 fail locally with EmailAuthBlockedError!
                email_mod.auth_latch.reset_for_tests()
                old_ts = int(time.time()) - 2000
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 2, "fp": email_mod.credential_fingerprint(base_cfg), "detail": "stale 401", "at": old_ts}
                )
                self.ews_srv.failed_auth_attempts = 0
                self.ews_srv.inject_ntlm_401_count = 10
                self.ews_srv.auth_delay_sec = 0.08
                try:
                    results = await asyncio.gather(
                        *(email_mod.tool_list_folders({}) for _ in range(4)),
                        return_exceptions=True,
                    )
                    remaining_injected = self.ews_srv.inject_ntlm_401_count
                finally:
                    self.ews_srv.auth_delay_sec = 0.0
                    self.ews_srv.inject_ntlm_401_count = 0

                self.assertEqual(self.ews_srv.failed_auth_attempts, 1, "Cooldown probe must allow strictly 1 AD attempt")
                self.assertEqual(remaining_injected, 9)
                self.assertTrue(email_mod.auth_latch.is_latched_for(base_cfg))
                blocked_count = sum(1 for r in results if isinstance(r, email_mod.EmailAuthBlockedError))
                ews_auth_count = sum(1 for r in results if isinstance(r, ews.EwsAuthError))
                self.assertEqual(ews_auth_count, 1)
                self.assertEqual(blocked_count, 3)

                # 3b) Live keep-alive EwsPoller MUST NOT mask an expired password after concurrent MCP strike-1:
                #     It must drop its keep-alive socket, wait out cooldown, and latch cleanly on strike 2!
                self._set_config(password="CorpPass!2026", username="CORP\\bot")
                good_cfg_ka = email_mod.load_active_config()
                email_mod.auth_latch.reset_for_tests()
                email_mod.auth_latch.transient_retry_cooldown_sec = 0.08
                self.kv_store.clear()
                self.reported_statuses.clear()
                ka_poller = email_mod.EwsPoller(
                    email_mod.conn,
                    email_mod.state_store,
                    poll_interval_override_sec=0.04,
                    auth_retry_cooldown_sec=0.08,
                )
                ka_task = ka_poller.start(cfg_override=good_cfg_ka)
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not any(st == "ok" for st, _ in self.reported_statuses):
                        await asyncio.sleep(0.02)
                    self.assertTrue(any(st == "ok" for st, _ in self.reported_statuses))
                    # Simulate AD password expiry (server now rejects fresh logins, while poller holds keep-alive)
                    self.ews_srv.failed_auth_attempts = 0
                    self.ews_srv.accepted_users["CORP\\bot"] = "RotatedNewPass!99"
                    # Short-lived MCP call opens fresh connection -> fails (strike 1)!
                    with self.assertRaises(ews.EwsAuthError):
                        await email_mod.tool_list_folders({})
                    self.assertEqual(self.ews_srv.failed_auth_attempts, 1)
                    self.assertFalse(email_mod.auth_latch.is_latched_for(good_cfg_ka))
                    # EwsPoller must drop its keep-alive socket, wait cooldown, re-verify fresh -> strike 2 -> LATCH!
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not email_mod.auth_latch.is_latched_for(good_cfg_ka):
                        await asyncio.sleep(0.03)
                    self.assertTrue(email_mod.auth_latch.is_latched_for(good_cfg_ka))
                    self.assertEqual(
                        self.ews_srv.failed_auth_attempts,
                        2,
                        "Keep-alive poller must drop socket on strike-1 and latch strictly on attempt #2",
                    )
                finally:
                    self.ews_srv.accepted_users["CORP\\bot"] = "CorpPass!2026"
                    ka_poller.stop()
                    await asyncio.wait_for(ka_task, timeout=5.0)

                # 4) Single-flight gate during strike-1 cooldown:
                #    Concurrent MCP + outbox calls are rejected locally (retryable) with 0 AD requests and NO premature latch!
                email_mod.auth_latch.reset_for_tests()
                self.kv_store.clear()
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, base_cfg, fresh_auth=True, service="ews")
                self.assertFalse(
                    await email_mod.auth_latch.record_runtime_auth_failure(
                        email_mod.conn, base_cfg, "transient 401", service="ews", cooldown_sec=5.0
                    )
                )
                reqs_before = self.ews_srv.total_requests
                with self.assertRaises(email_mod.EmailAuthBlockedError) as ctx_blk:
                    await email_mod.tool_list_folders({})
                self.assertTrue(ctx_blk.exception.retryable)
                with self.assertRaises(OutboxError) as ctx_out:
                    await email_mod.handle_outbox({
                        "action": "send",
                        "target": {"channelId": "alice@corp.example.com"},
                        "payload": {"text": "queued during cooldown"},
                    })
                self.assertEqual(ctx_out.exception.disposition, "retryable")
                self.assertEqual(self.ews_srv.total_requests, reqs_before)
                self.assertFalse(email_mod.auth_latch.is_latched_for(base_cfg), "Local gate block must not trip strike 2")

                # 5) Cooldown recovery probe during discovery (explicit EWS without explicit username) uses AuthBudget(1)!
                self._set_config(password="WrongPass!99", username="")
                disc_cfg = email_mod.load_active_config()
                email_mod.auth_latch.reset_for_tests()
                email_mod.endpoint_manager.reset_for_tests()
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 2, "fp": email_mod.credential_fingerprint(disc_cfg), "detail": "stale 401", "at": old_ts}
                )
                self.ews_srv.failed_auth_attempts = 0
                with self.assertRaises(email_mod.EmailAuthError):
                    await email_mod.tool_list_folders({})
                self.assertEqual(
                    self.ews_srv.failed_auth_attempts,
                    1,
                    "Discovery during cooldown probe must spend strictly 1 AD auth attempt (not 2)",
                )
                self.assertTrue(email_mod.auth_latch.is_latched_for(disc_cfg))

                # 6) Concurrent `on_ready()` / `poller.restart()` flaps after live latched cooldown expiry
                #    genuinely exercise `try_cooldown_unlatch_on_reconnect -> poller.restart()` vs `ensure_started()`!
                self._set_config(password="CorpPass!2026", username="CORP\\bot")
                good_cfg = email_mod.load_active_config()
                email_mod.auth_latch.reset_for_tests()
                email_mod.endpoint_manager.reset_for_tests()
                fresh_ts = int(time.time())
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 2, "fp": email_mod.credential_fingerprint(good_cfg), "detail": "fresh 401", "at": fresh_ts}
                )
                test_poller = email_mod.MailRuntimePoller(
                    email_mod.conn,
                    email_mod.state_store,
                    poll_interval_override_sec=0.05,
                    auth_retry_cooldown_sec=0.05,
                )
                orig_run_loop = test_poller.run_loop
                orig_restart = test_poller.restart
                active_loops = 0
                max_concurrent_loops = 0
                started_loops = 0
                restart_calls = 0

                async def _tracked_run_loop():
                    nonlocal active_loops, max_concurrent_loops, started_loops
                    active_loops += 1
                    started_loops += 1
                    max_concurrent_loops = max(max_concurrent_loops, active_loops)
                    try:
                        await orig_run_loop()
                    finally:
                        active_loops -= 1

                async def _tracked_restart():
                    nonlocal restart_calls
                    restart_calls += 1
                    return await orig_restart()

                test_poller.run_loop = _tracked_run_loop  # type: ignore[method-assign]
                test_poller.restart = _tracked_restart  # type: ignore[method-assign]
                with patch.object(email_mod, "poller", test_poller):
                    try:
                        # First start enters live latched waiting state (fresh_ts < 30 min -> stays latched)
                        await email_mod.on_ready()
                        deadline = time.monotonic() + 3.0
                        while time.monotonic() < deadline and (
                            started_loops < 1 or not email_mod.auth_latch.is_latched_for(good_cfg)
                        ):
                            await asyncio.sleep(0.02)
                        self.assertTrue(email_mod.auth_latch.is_latched_for(good_cfg))
                        self.assertEqual(started_loops, 1)
                        self.assertEqual(restart_calls, 0)

                        # Roll back _latched_at past 30 min and fire 5 concurrent reconnect `on_ready()` calls!
                        email_mod.auth_latch._latched_at = old_ts
                        await asyncio.gather(*(email_mod.on_ready() for _ in range(5)))
                        await asyncio.sleep(0.15)
                        self.assertEqual(restart_calls, 1, "Exactly 1 reconnect must trigger poller.restart()")
                        self.assertEqual(max_concurrent_loops, 1, "Rapid on_ready() flaps must never spawn concurrent pollers")
                        self.assertEqual(started_loops, 2, "Must transition cleanly from 1 latched task to 1 recovery task")
                    finally:
                        test_poller.stop()
                        if test_poller._task is not None:
                            await asyncio.wait_for(test_poller._task, timeout=5.0)

                # 7) EWS `context/read` with zero Exchange network calls MUST NOT mark_auth_ok or clear cooldown latch!
                self._set_config(password="CorpPass!2026", username="CORP\\bot")
                good_cfg = email_mod.load_active_config()
                email_mod.auth_latch.reset_for_tests()
                email_mod.state_store.load_from_json(None)
                self.kv_store[email_mod.KV_AUTH_LATCH_KEY] = json.dumps(
                    {"v": 2, "fp": email_mod.credential_fingerprint(good_cfg), "detail": "stale 401", "at": old_ts}
                )
                reqs_before = self.ews_srv.total_requests
                empty_ctx = await email_mod.handle_context({"threadId": "email:unknown@corp.example.com", "limit": 10})
                self.assertEqual(empty_ctx["messages"], [])
                self.assertEqual(self.ews_srv.total_requests, reqs_before)
                self.assertTrue(
                    email_mod.auth_latch.is_cooldown_probe_pending(),
                    "No-op EWS context/read must not clear _pending_cooldown_probe",
                )
                self.assertIn(email_mod.KV_AUTH_LATCH_KEY, self.kv_store)
                self.assertFalse(email_mod.auth_latch.has_succeeded_for(good_cfg))

                # Also verify cursor_offset >= len(cached_item_ids) sends 0 SOAP requests and does not mark_auth_ok
                email_mod.state_store.record_thread(
                    thread_id="email:cursor-eof@corp.example.com",
                    root_id="<cursor-eof@corp.example.com>",
                    message_id="<cursor-eof@corp.example.com>",
                    subject="Cursor EOF",
                    reply_to="alice@corp.example.com",
                    ews_item_id="ITEM-EOF",
                    folder="INBOX",
                )
                eof_ctx = await email_mod.handle_context(
                    {"threadId": "email:cursor-eof@corp.example.com", "cursor": "5", "limit": 10}
                )
                self.assertEqual(eof_ctx["messages"], [])
                self.assertEqual(self.ews_srv.total_requests, reqs_before)
                self.assertTrue(email_mod.auth_latch.is_cooldown_probe_pending())

                # 8) Synchronous `release_auth_slot()`: task cancellation while auth_latch._lock is contended
                #    MUST NEVER leak `_probe_in_flight = True`!
                email_mod.auth_latch.reset_for_tests()
                self.kv_store.clear()
                slot_acquired = asyncio.Event()

                async def _cancelled_probe():
                    async with email_mod.auth_latch.auth_attempt(email_mod.conn, good_cfg):
                        slot_acquired.set()
                        await asyncio.sleep(10.0)

                probe_task = asyncio.create_task(_cancelled_probe())
                await slot_acquired.wait()
                self.assertTrue(email_mod.auth_latch._probe_in_flight)
                # Hold auth_latch's lock from another task while cancelling probe_task!
                async with email_mod.auth_latch._get_lock():
                    probe_task.cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await probe_task
                    self.assertFalse(
                        email_mod.auth_latch._probe_in_flight,
                        "release_auth_slot() must clear _probe_in_flight synchronously without awaiting _lock",
                    )

                # 9) Already-authenticated rediscover with expired password spends strictly <= 2 AD attempts & latches!
                self._set_config(password="ExpiredAfterRediscover!99", username="")
                redisc_cfg = email_mod.load_active_config()
                email_mod.auth_latch.reset_for_tests()
                email_mod.endpoint_manager.reset_for_tests()
                self.kv_store.clear()
                # Mark as previously succeeded so 2-strike policy is active
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, redisc_cfg, fresh_auth=True, service="ews")
                self.ews_srv.failed_auth_attempts = 0
                with self.assertRaises(email_mod.EmailAuthError):
                    await email_mod.tool_list_folders({})
                self.assertEqual(self.ews_srv.failed_auth_attempts, 2)
                self.assertTrue(
                    email_mod.auth_latch.is_latched_for(redisc_cfg),
                    "2 failed AD attempts during rediscovery must trip latch immediately (never allow a 3rd attempt)",
                )

                # 10) NtlmHttpClient non-2xx (302/503) and HTTP 200 SOAP Fault must NOT set `_saw_fresh_auth = True`,
                #     and `_open_connection()` resets any stale flag!
                self._set_config(password="CorpPass!2026", username="CORP\\bot")
                for non_2xx in (302, 503):
                    self.ews_srv.forced_http_status = non_2xx
                    c_non2xx = ntlm.NtlmHttpClient(self.ews_srv.ews_url)
                    try:
                        st, _, _ = c_non2xx.request("POST", b"<ping/>", username="CORP\\bot", password="CorpPass!2026")
                        self.assertEqual(st, non_2xx)
                        self.assertFalse(c_non2xx.consume_fresh_auth_flag(), f"NTLM HTTP {non_2xx} must not set fresh_auth")
                        st_b, _, _ = c_non2xx.request(
                            "POST", b"<ping/>", username="CORP\\bot", password="CorpPass!2026", auth_mode="basic"
                        )
                        self.assertEqual(st_b, non_2xx)
                        self.assertFalse(c_non2xx.consume_fresh_auth_flag(), f"Basic HTTP {non_2xx} must not set fresh_auth")
                    finally:
                        self.ews_srv.forced_http_status = None
                        c_non2xx.close()

                # HTTP 200 SOAP Fault clears fresh_auth, and _open_connection resets stale True
                c_fault = email_mod.make_ews_client(email_mod.load_active_config())
                try:
                    self.ews_srv.soap_fault_code = "ErrorAccessDenied"
                    with self.assertRaises(ews.EwsAuthError):
                        c_fault.get_folder("INBOX")
                    self.assertFalse(c_fault.consume_fresh_auth_flag(), "SOAP Fault must not leave fresh_auth=True")
                    # Simulate stale True before reconnect -> _open_connection resets it
                    c_fault._http._saw_fresh_auth = True
                    c_fault._http._open_connection(2.0)
                    self.assertFalse(c_fault.consume_fresh_auth_flag(), "_open_connection must reset stale _saw_fresh_auth")
                finally:
                    self.ews_srv.soap_fault_code = None
                    c_fault.close()

                # 11) Post-cooldown SMTP strike-1 does NOT single-flight concurrent IMAP reads,
                #     while still single-flighting SMTP sends!
                email_mod.auth_latch.reset_for_tests()
                self.kv_store.clear()
                await email_mod.auth_latch.mark_auth_ok(email_mod.conn, good_cfg, fresh_auth=True, service="imap")
                self.assertFalse(
                    await email_mod.auth_latch.record_runtime_auth_failure(
                        email_mod.conn, good_cfg, "SMTP 535", service="smtp", cooldown_sec=0.05
                    )
                )
                # During cooldown, IMAP is still paused to protect shared AD
                with self.assertRaises(email_mod.EmailAuthBlockedError):
                    await email_mod.auth_latch.acquire_auth_slot(email_mod.conn, good_cfg, service="imap")
                # Once cooldown expires, concurrent IMAP reads run freely (held_slot=False)
                await asyncio.sleep(0.06)
                held_imap_1 = await email_mod.auth_latch.acquire_auth_slot(email_mod.conn, good_cfg, service="imap")
                held_imap_2 = await email_mod.auth_latch.acquire_auth_slot(email_mod.conn, good_cfg, service="imap")
                self.assertFalse(held_imap_1)
                self.assertFalse(held_imap_2)
                # Meanwhile SMTP send IS single-flighted (second concurrent SMTP is blocked)
                held_smtp = await email_mod.auth_latch.acquire_auth_slot(email_mod.conn, good_cfg, service="smtp")
                self.assertTrue(held_smtp)
                try:
                    with self.assertRaises(email_mod.EmailAuthBlockedError):
                        await email_mod.auth_latch.acquire_auth_slot(email_mod.conn, good_cfg, service="smtp")
                finally:
                    email_mod.auth_latch.release_auth_slot()

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
