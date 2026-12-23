#!/usr/bin/env python3
"""Unit and local mock IMAP/SMTP E2E test suite for the Universal Email YCP v1.0 connector."""

from __future__ import annotations

import asyncio
import base64
import contextlib
import email
import email.header
import email.mime.application
import email.mime.base
import email.mime.multipart
import email.mime.text
import email.utils
import importlib.util
import json
import os
import re
import select
import socket
import socketserver
import subprocess
import sys
import threading
import time
import unittest
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Set, Tuple
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[1]
EMAIL_DIR = ROOT / "connectors" / "email"
SDK_DIR = ROOT / "sdks" / "python"
if str(SDK_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_DIR))

from yi_connector import OutboxError  # noqa: E402


def _load_email_module():
    spec = importlib.util.spec_from_file_location("email_connector_main", EMAIL_DIR / "main.py")
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules["email_connector_main"] = mod
    spec.loader.exec_module(mod)
    return mod


email_mod = _load_email_module()


# ---------- Email Builder Helpers (Pure ASCII Source, Real Unicode Runtime) ----------


def build_raw_email(
    *,
    sender: str,
    to: str,
    subject: str,
    body_text: Optional[str] = None,
    body_html: Optional[str] = None,
    message_id: str = "<msg-1@example.com>",
    in_reply_to: Optional[str] = None,
    references: Optional[str] = None,
    cc: Optional[str] = None,
    reply_to: Optional[str] = None,
    date: str = "Mon, 22 Dec 2026 02:30:00 +0000",
    charset: str = "utf-8",
    extra_headers: Optional[Dict[str, str]] = None,
    attachments: Optional[List[Tuple[str, str, bytes]]] = None,
) -> bytes:
    """Build raw RFC 822 email bytes with explicit charset, optional HTML, and attachments."""
    if attachments or (body_text is not None and body_html is not None):
        outer: email.message.Message = email.mime.multipart.MIMEMultipart("mixed")
        if body_text is not None and body_html is not None:
            alt = email.mime.multipart.MIMEMultipart("alternative")
            alt.attach(email.mime.text.MIMEText(body_text, "plain", charset))
            alt.attach(email.mime.text.MIMEText(body_html, "html", charset))
            outer.attach(alt)
        elif body_text is not None:
            outer.attach(email.mime.text.MIMEText(body_text, "plain", charset))
        elif body_html is not None:
            outer.attach(email.mime.text.MIMEText(body_html, "html", charset))
        for fname, mime_type, data in attachments or []:
            maintype, subtype = mime_type.split("/", 1) if "/" in mime_type else ("application", "octet-stream")
            part = email.mime.base.MIMEBase(maintype, subtype)
            part.set_payload(data)
            email.encoders.encode_base64(part)
            part.add_header("Content-Disposition", "attachment", filename=fname)
            outer.attach(part)
        msg = outer
    elif body_html is not None:
        msg = email.mime.text.MIMEText(body_html, "html", charset)
    else:
        msg = email.mime.text.MIMEText(body_text or "", "plain", charset)

    msg["From"] = sender
    msg["To"] = to
    if cc:
        msg["Cc"] = cc
    if reply_to:
        msg["Reply-To"] = reply_to
    msg["Subject"] = str(email.header.Header(subject, charset))
    msg["Date"] = date
    msg["Message-ID"] = message_id
    if in_reply_to:
        msg["In-Reply-To"] = in_reply_to
    if references:
        msg["References"] = references
    for k, v in (extra_headers or {}).items():
        msg[k] = v
    return msg.as_bytes()


# ---------- In-Process Loopback Mock IMAP4 Server ----------


@dataclass
class _MockImapMessage:
    uid: int
    raw: bytes
    flags: Set[str] = field(default_factory=set)
    internal_date: datetime = field(default_factory=lambda: datetime(2026, 12, 22, 2, 0, tzinfo=timezone.utc))


def _unquote_imap_arg(token: str) -> str:
    s = token.strip()
    if s.startswith('"') and s.endswith('"') and len(s) >= 2:
        s = s[1:-1].replace('\\"', '"').replace("\\\\", "\\")
    return s


def _tokenize_imap_search(expr: str) -> List[str]:
    tokens: List[str] = []
    i = 0
    n = len(expr)
    while i < n:
        while i < n and expr[i] in " \t":
            i += 1
        if i >= n:
            break
        if expr[i] == '"':
            i += 1
            buf: List[str] = []
            while i < n:
                if expr[i] == "\\" and i + 1 < n:
                    buf.append(expr[i + 1])
                    i += 2
                elif expr[i] == '"':
                    i += 1
                    break
                else:
                    buf.append(expr[i])
                    i += 1
            tokens.append("".join(buf))
        else:
            j = i
            while j < n and expr[j] not in " \t":
                j += 1
            tokens.append(expr[i:j])
            i = j
    return tokens


class MockImapServer:
    """In-process RFC 3501 + RFC 2177 mock IMAP4 server on 127.0.0.1."""

    def __init__(
        self,
        *,
        username: str = "bot@example.com",
        password: str = "app-secret-1234",
        uidvalidity: int = 1001,
        support_idle: bool = True,
        reject_idle: bool = False,
    ) -> None:
        self.username = username
        self.password = password
        self.support_idle = support_idle
        self.reject_idle = reject_idle
        self.support_id = False
        self.id_commands: List[str] = []
        self.echo_bad_password = False
        self.fetch_chunk_size: Optional[int] = None
        self.truncate_fetch_after: Optional[int] = None
        self.lock = threading.Lock()
        self.folders: Dict[str, Dict[str, Any]] = {
            "INBOX": {"uidvalidity": uidvalidity, "next_uid": 1, "messages": []},
            "Sent": {"uidvalidity": uidvalidity + 1, "next_uid": 1, "messages": []},
            "Archive": {"uidvalidity": uidvalidity + 2, "next_uid": 1, "messages": [], "flags": [r"\HasChildren"]},
            "Archive/2026": {"uidvalidity": uidvalidity + 3, "next_uid": 1, "messages": []},
            "Archive/2025": {"uidvalidity": uidvalidity + 4, "next_uid": 1, "messages": []},
            "Shared/ReadOnly": {"uidvalidity": uidvalidity + 5, "next_uid": 1, "messages": [], "readonly": True},
            "[Container]": {
                "uidvalidity": uidvalidity + 6,
                "next_uid": 1,
                "messages": [],
                "flags": [r"\Noselect", r"\HasChildren"],
            },
            "[Container]/Alerts": {"uidvalidity": uidvalidity + 7, "next_uid": 1, "messages": []},
            email_mod.encode_imap_utf7("R&D"): {"uidvalidity": uidvalidity + 8, "next_uid": 1, "messages": []},
            email_mod.encode_imap_utf7("\u91cd\u8981"): {"uidvalidity": uidvalidity + 9, "next_uid": 1, "messages": []},
        }
        self._idle_clients: List[Tuple[socket.socket, str]] = []
        self.idle_entered_event = threading.Event()
        self.idle_count = 0
        self.done_count = 0
        self.search_commands: List[str] = []
        self.connection_count = 0
        self.active_connections = 0
        self.max_concurrent_connections = 0
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.port: int = 0

    def add_message(
        self,
        raw: bytes,
        *,
        folder: str = "INBOX",
        seen: bool = False,
        internal_date: Optional[datetime] = None,
    ) -> int:
        with self.lock:
            box = self.folders[folder]
            uid = int(box["next_uid"])
            box["next_uid"] = uid + 1
            flags = {r"\Seen"} if seen else set()
            msg = _MockImapMessage(
                uid=uid,
                raw=raw,
                flags=flags,
                internal_date=internal_date or datetime(2026, 12, 22, 3, 0, tzinfo=timezone.utc),
            )
            box["messages"].append(msg)
            count = len(box["messages"])
            listeners = [sock for sock, fname in self._idle_clients if fname == folder]
        for sock in listeners:
            try:
                sock.sendall(f"* {count} EXISTS\r\n".encode("ascii"))
            except Exception:
                pass
        return uid

    def reset_uidvalidity(self, new_uv: int, *, folder: str = "INBOX") -> None:
        with self.lock:
            self.folders[folder]["uidvalidity"] = new_uv

    def get_message(self, uid: int, *, folder: str = "INBOX") -> Optional[_MockImapMessage]:
        with self.lock:
            for m in self.folders[folder]["messages"]:
                if m.uid == uid:
                    return m
        return None

    def start(self) -> None:
        parent = self

        class _Handler(socketserver.BaseRequestHandler):
            def _send(self, text: str) -> None:
                self.request.sendall(text.encode("ascii"))

            def _read_line(self, buf: bytearray) -> Optional[bytes]:
                while True:
                    idx = buf.find(b"\n")
                    if idx != -1:
                        line = bytes(buf[: idx + 1])
                        del buf[: idx + 1]
                        return line
                    chunk = self.request.recv(4096)
                    if not chunk:
                        return None
                    buf.extend(chunk)

            def handle(self) -> None:
                with parent.lock:
                    parent.connection_count += 1
                    parent.active_connections += 1
                    if parent.active_connections > parent.max_concurrent_connections:
                        parent.max_concurrent_connections = parent.active_connections

                authed = False
                selected: Optional[str] = None
                buf = bytearray()
                try:
                    self.request.settimeout(15.0)
                    cap_list = ["IMAP4rev1"]
                    if parent.support_idle:
                        cap_list.append("IDLE")
                    if parent.support_id:
                        cap_list.append("ID")
                    caps = " ".join(cap_list)
                    self._send(f"* OK [CAPABILITY {caps}] Mock IMAP4 ready\r\n")
                    while True:
                        raw_line = self._read_line(buf)
                        if not raw_line:
                            break
                        line = raw_line.decode("utf-8", errors="replace").strip()
                        if not line:
                            continue
                        parts = line.split(" ", 2)
                        if len(parts) < 2:
                            continue
                        tag, cmd = parts[0], parts[1].upper()
                        rest = parts[2] if len(parts) > 2 else ""

                        if cmd == "CAPABILITY":
                            self._send(f"* CAPABILITY {caps}\r\n{tag} OK CAPABILITY completed\r\n")
                        elif cmd == "NOOP":
                            self._send(f"{tag} OK NOOP completed\r\n")
                        elif cmd == "LOGOUT":
                            self._send(f"* BYE Logging out\r\n{tag} OK LOGOUT completed\r\n")
                            break
                        elif cmd == "LOGIN":
                            args = _tokenize_imap_search(rest)
                            if len(args) >= 2 and args[0] == parent.username and args[1] == parent.password:
                                authed = True
                                self._send(f"{tag} OK LOGIN completed\r\n")
                            else:
                                leaked = f" (attempted password={args[1]})" if (parent.echo_bad_password and len(args) >= 2) else ""
                                self._send(f"{tag} NO [AUTHENTICATIONFAILED] Invalid credentials{leaked}\r\n")
                        elif not authed:
                            self._send(f"{tag} BAD Must authenticate first\r\n")
                        elif cmd == "ID":
                            with parent.lock:
                                parent.id_commands.append(rest)
                            self._send(f'* ID ("name" "MockIMAP" "version" "1.0")\r\n{tag} OK ID completed\r\n')
                        elif cmd == "LIST":
                            with parent.lock:
                                entries = [(fname, list(box.get("flags") or [r"\HasNoChildren"])) for fname, box in parent.folders.items()]
                            for fname, fflags in entries:
                                escaped = fname.replace("\\", "\\\\").replace('"', '\\"')
                                flag_str = " ".join(fflags)
                                self._send(f'* LIST ({flag_str}) "/" "{escaped}"\r\n')
                            self._send(f"{tag} OK LIST completed\r\n")
                        elif cmd in ("SELECT", "EXAMINE"):
                            folder_name = _unquote_imap_arg(rest)
                            with parent.lock:
                                box = parent.folders.get(folder_name)
                                if box is None:
                                    self._send(f"{tag} NO Mailbox does not exist\r\n")
                                    continue
                                if any(f.lower() == r"\noselect" for f in (box.get("flags") or [])):
                                    self._send(f"{tag} NO Mailbox is not selectable (\\Noselect)\r\n")
                                    continue
                                selected = folder_name
                                count = len(box["messages"])
                                uv = box["uidvalidity"]
                                is_ro = bool(box.get("readonly")) or cmd == "EXAMINE"
                            access_code = "READ-ONLY" if is_ro else "READ-WRITE"
                            ro_untagged = "* OK [READ-ONLY] Mailbox is read-only\r\n" if is_ro else ""
                            self._send(
                                f"* {count} EXISTS\r\n"
                                f"* OK [UIDVALIDITY {uv}] UIDs valid\r\n"
                                f"{ro_untagged}"
                                f"{tag} OK [{access_code}] {cmd} completed\r\n"
                            )
                        elif cmd == "STATUS":
                            m = re.match(r'^("(?:\\.|[^"\\])*"|\S+)\s+\(([^)]+)\)$', rest.strip())
                            if not m:
                                self._send(f"{tag} BAD Invalid STATUS\r\n")
                                continue
                            fname = _unquote_imap_arg(m.group(1))
                            with parent.lock:
                                box = parent.folders.get(fname)
                            if box is None:
                                self._send(f"{tag} NO Mailbox does not exist\r\n")
                            else:
                                self._send(f'* STATUS "{fname}" (UIDVALIDITY {box["uidvalidity"]})\r\n{tag} OK STATUS completed\r\n')
                        elif cmd == "IDLE":
                            if not selected:
                                self._send(f"{tag} BAD Select a mailbox first\r\n")
                                continue
                            if parent.reject_idle or not parent.support_idle:
                                self._send(f"{tag} NO IDLE not supported\r\n")
                                continue
                            self._send("+ idling\r\n")
                            entry = (self.request, selected)
                            with parent.lock:
                                parent.idle_count += 1
                                parent._idle_clients.append(entry)
                            parent.idle_entered_event.set()
                            try:
                                while True:
                                    idle_line = self._read_line(buf)
                                    if idle_line is None:
                                        return
                                    if idle_line.strip().upper() == b"DONE":
                                        with parent.lock:
                                            parent.done_count += 1
                                        break
                            finally:
                                with parent.lock:
                                    if entry in parent._idle_clients:
                                        parent._idle_clients.remove(entry)
                            self._send(f"{tag} OK IDLE terminated\r\n")
                        elif cmd == "UID":
                            if not selected:
                                self._send(f"{tag} BAD Select a mailbox first\r\n")
                                continue
                            self._handle_uid(tag, selected, rest)
                        else:
                            self._send(f"{tag} BAD Unsupported command {cmd}\r\n")
                except (ConnectionResetError, BrokenPipeError, OSError):
                    pass
                finally:
                    with parent.lock:
                        parent.active_connections -= 1

            def _handle_uid(self, tag: str, folder: str, rest: str) -> None:
                sub_parts = rest.split(" ", 1)
                sub = sub_parts[0].upper()
                args = sub_parts[1] if len(sub_parts) > 1 else ""

                if sub == "SEARCH":
                    with parent.lock:
                        parent.search_commands.append(args)
                        msgs = list(parent.folders[folder]["messages"])
                    matched = self._match_search(msgs, args)
                    uid_str = " ".join(str(m.uid) for m in matched)
                    self._send(f"* SEARCH{(' ' + uid_str) if uid_str else ''}\r\n{tag} OK UID SEARCH completed\r\n")
                elif sub == "FETCH":
                    m = re.match(r"^(\d+)\s+(.+)$", args.strip())
                    if not m:
                        self._send(f"{tag} BAD Invalid UID FETCH\r\n")
                        continue_ret = None
                        return continue_ret
                    uid = int(m.group(1))
                    item_spec = m.group(2).strip()
                    upper_spec = item_spec.upper()
                    is_peek = ".PEEK" in upper_spec
                    is_header_fields = "HEADER.FIELDS" in upper_spec
                    with parent.lock:
                        msgs = parent.folders[folder]["messages"]
                        found_seq = None
                        found_msg: Optional[_MockImapMessage] = None
                        for idx, msg in enumerate(msgs, start=1):
                            if msg.uid == uid:
                                found_seq = idx
                                found_msg = msg
                                if not is_peek:
                                    msg.flags.add(r"\Seen")
                                break
                    if found_msg is None or found_seq is None:
                        self._send(f"{tag} OK UID FETCH completed\r\n")
                        return
                    if is_header_fields:
                        sep = found_msg.raw.find(b"\r\n\r\n")
                        if sep == -1:
                            sep = found_msg.raw.find(b"\n\n")
                            payload = found_msg.raw[: sep + 2] if sep != -1 else found_msg.raw
                        else:
                            payload = found_msg.raw[: sep + 4]
                        resp_key = "BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES X-YI-CONSOLE-BOT)]"
                    else:
                        payload = found_msg.raw
                        resp_key = "BODY[]"
                    header = f"* {found_seq} FETCH (UID {uid} {resp_key} {{{len(payload)}}}\r\n".encode("ascii")
                    tail = f")\r\n{tag} OK UID FETCH completed\r\n".encode("ascii")
                    if parent.truncate_fetch_after is not None:
                        self.request.sendall(header + payload[: parent.truncate_fetch_after])
                        self.request.close()
                        return
                    if parent.fetch_chunk_size is not None and parent.fetch_chunk_size > 0:
                        self.request.sendall(header)
                        step = parent.fetch_chunk_size
                        for off in range(0, len(payload), step):
                            self.request.sendall(payload[off : off + step])
                            time.sleep(0.001)
                        self.request.sendall(tail)
                    else:
                        self.request.sendall(header + payload + tail)
                elif sub == "STORE":
                    m = re.match(r"^(\d+)\s+\+FLAGS(?:\.SILENT)?\s+\(([^)]*)\)$", args.strip(), re.IGNORECASE)
                    if m:
                        uid = int(m.group(1))
                        add_flags = {f for f in m.group(2).split() if f}
                        with parent.lock:
                            for msg in parent.folders[folder]["messages"]:
                                if msg.uid == uid:
                                    msg.flags.update(add_flags)
                                    break
                    self._send(f"{tag} OK UID STORE completed\r\n")
                else:
                    self._send(f"{tag} BAD Unsupported UID subcommand {sub}\r\n")

            def _match_search(self, msgs: List[_MockImapMessage], expr: str) -> List[_MockImapMessage]:
                tokens = _tokenize_imap_search(expr)
                matched: List[_MockImapMessage] = []
                max_uid = max((m.uid for m in msgs), default=0)

                for msg in msgs:
                    parsed = email.message_from_bytes(msg.raw)
                    ok = True
                    i = 0
                    while i < len(tokens) and ok:
                        kw = tokens[i].upper()
                        if kw == "ALL":
                            i += 1
                        elif kw == "UNSEEN":
                            if r"\Seen" in msg.flags:
                                ok = False
                            i += 1
                        elif kw == "UID" and i + 1 < len(tokens):
                            rng = tokens[i + 1]
                            start_s, end_s = rng.split(":", 1) if ":" in rng else (rng, rng)
                            start_u = int(start_s)
                            end_u = max_uid if end_s == "*" else int(end_s)
                            # Mimic RFC 3501 section 6.4.8 sequence-range swap when start > max_uid.
                            lo, hi = (start_u, end_u) if start_u <= end_u else (end_u, start_u)
                            if not (lo <= msg.uid <= hi):
                                ok = False
                            i += 2
                        elif kw == "SINCE" and i + 1 < len(tokens):
                            dt = datetime.strptime(tokens[i + 1], "%d-%b-%Y").replace(tzinfo=timezone.utc)
                            if msg.internal_date.date() < dt.date():
                                ok = False
                            i += 2
                        elif kw == "FROM" and i + 1 < len(tokens):
                            term = tokens[i + 1].lower()
                            val = email_mod.decode_mime_header(parsed.get("From")).lower()
                            raw_hdr = str(parsed.get("From") or "").lower()
                            if term not in val and term not in raw_hdr:
                                ok = False
                            i += 2
                        elif kw == "SUBJECT" and i + 1 < len(tokens):
                            term = tokens[i + 1].lower()
                            val = email_mod.decode_mime_header(parsed.get("Subject")).lower()
                            raw_hdr = str(parsed.get("Subject") or "").lower()
                            if term not in val and term not in raw_hdr:
                                ok = False
                            i += 2
                        elif kw == "TEXT" and i + 1 < len(tokens):
                            term = tokens[i + 1].lower()
                            blob = msg.raw.decode("utf-8", errors="ignore").lower()
                            parsed_body = email_mod.parse_email_message(msg.raw, uid=msg.uid).formatted_text.lower()
                            if term not in blob and term not in parsed_body:
                                ok = False
                            i += 2
                        elif kw == "HEADER" and i + 2 < len(tokens):
                            hdr_name = tokens[i + 1]
                            term = tokens[i + 2].lower()
                            hdr_vals = " ".join(str(v) for v in (parsed.get_all(hdr_name) or [])).lower()
                            if term not in hdr_vals:
                                ok = False
                            i += 3
                        else:
                            i += 1
                    if ok:
                        matched.append(msg)
                return matched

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


# ---------- In-Process Loopback Mock SMTP Server ----------


class MockSmtpServer:
    """In-process mock SMTP server on 127.0.0.1 supporting EHLO, AUTH PLAIN/LOGIN, MAIL/RCPT/DATA."""

    def __init__(
        self,
        *,
        username: str = "bot@example.com",
        password: str = "app-secret-1234",
    ) -> None:
        self.username = username
        self.password = password
        self.lock = threading.Lock()
        self.sent_messages: List[Dict[str, Any]] = []
        self.forced_data_error: Optional[str] = None  # e.g. "451 4.7.0 Temporary failure"
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.port: int = 0

    def start(self) -> None:
        parent = self

        class _Handler(socketserver.BaseRequestHandler):
            def _send(self, text: str) -> None:
                self.request.sendall((text + "\r\n").encode("ascii"))

            def _read_line(self, buf: bytearray) -> Optional[bytes]:
                while True:
                    idx = buf.find(b"\n")
                    if idx != -1:
                        line = bytes(buf[: idx + 1])
                        del buf[: idx + 1]
                        return line
                    chunk = self.request.recv(4096)
                    if not chunk:
                        return None
                    buf.extend(chunk)

            def handle(self) -> None:
                buf = bytearray()
                authed = False
                mail_from = ""
                rcpt_tos: List[str] = []
                try:
                    self.request.settimeout(15.0)
                    self._send("220 mock-smtp.local ESMTP ready")
                    while True:
                        raw_line = self._read_line(buf)
                        if not raw_line:
                            break
                        line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                        upper = line.upper()

                        if upper.startswith("EHLO ") or upper == "EHLO":
                            self._send("250-mock-smtp.local\r\n250-AUTH PLAIN LOGIN\r\n250 SIZE 20971520")
                        elif upper.startswith("HELO "):
                            self._send("250 mock-smtp.local")
                        elif upper.startswith("AUTH PLAIN"):
                            parts = line.split(" ", 2)
                            if len(parts) == 3:
                                b64_token = parts[2].strip()
                            else:
                                self._send("334 ")
                                resp = self._read_line(buf)
                                if not resp:
                                    break
                                b64_token = resp.decode("ascii", errors="ignore").strip()
                            try:
                                decoded = base64.b64decode(b64_token).decode("utf-8")
                                segs = decoded.split("\x00")
                                user = segs[-2] if len(segs) >= 2 else ""
                                pwd = segs[-1] if len(segs) >= 2 else ""
                            except Exception:
                                user, pwd = "", ""
                            if user == parent.username and pwd == parent.password:
                                authed = True
                                self._send("235 2.7.0 Authentication successful")
                            else:
                                self._send("535 5.7.8 Authentication credentials invalid")
                        elif upper.startswith("AUTH LOGIN"):
                            parts = line.split(" ", 2)
                            if len(parts) == 3:
                                u_b64 = parts[2].strip()
                            else:
                                self._send("334 VXNlcm5hbWU6")
                                r1 = self._read_line(buf)
                                if not r1:
                                    break
                                u_b64 = r1.decode("ascii", errors="ignore").strip()
                            self._send("334 UGFzc3dvcmQ6")
                            r2 = self._read_line(buf)
                            if not r2:
                                break
                            p_b64 = r2.decode("ascii", errors="ignore").strip()
                            try:
                                user = base64.b64decode(u_b64).decode("utf-8")
                                pwd = base64.b64decode(p_b64).decode("utf-8")
                            except Exception:
                                user, pwd = "", ""
                            if user == parent.username and pwd == parent.password:
                                authed = True
                                self._send("235 2.7.0 Authentication successful")
                            else:
                                self._send("535 5.7.8 Authentication credentials invalid")
                        elif upper.startswith("MAIL FROM:"):
                            if not authed:
                                self._send("530 Authentication required")
                                continue
                            m = re.search(r"<([^>]*)>", line)
                            mail_from = m.group(1) if m else line.split(":", 1)[1].strip()
                            rcpt_tos = []
                            self._send("250 2.1.0 Ok")
                        elif upper.startswith("RCPT TO:"):
                            if not authed:
                                self._send("530 Authentication required")
                                continue
                            m = re.search(r"<([^>]*)>", line)
                            rcpt = m.group(1) if m else line.split(":", 1)[1].strip()
                            rcpt_tos.append(rcpt)
                            self._send("250 2.1.5 Ok")
                        elif upper == "DATA":
                            if not authed:
                                self._send("530 Authentication required")
                                continue
                            if parent.forced_data_error:
                                self._send(parent.forced_data_error)
                                continue
                            self._send("354 End data with <CR><LF>.<CR><LF>")
                            data_lines: List[bytes] = []
                            while True:
                                dline = self._read_line(buf)
                                if dline is None:
                                    return
                                if dline in (b".\r\n", b".\n"):
                                    break
                                if dline.startswith(b".."):
                                    dline = dline[1:]
                                data_lines.append(dline)
                            raw_msg = b"".join(data_lines)
                            parsed = email.message_from_bytes(raw_msg)
                            with parent.lock:
                                parent.sent_messages.append(
                                    {
                                        "mail_from": mail_from,
                                        "rcpt_tos": list(rcpt_tos),
                                        "raw": raw_msg,
                                        "parsed": parsed,
                                    }
                                )
                            self._send("250 2.0.0 Ok: queued")
                        elif upper == "RSET":
                            mail_from = ""
                            rcpt_tos = []
                            self._send("250 Ok")
                        elif upper == "NOOP":
                            self._send("250 Ok")
                        elif upper == "QUIT":
                            self._send("221 2.0.0 Bye")
                            break
                        else:
                            self._send("502 Command not implemented")
                except (ConnectionResetError, BrokenPipeError, OSError):
                    pass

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


# ---------- Test Suite ----------


class TestEmailManifestAndCodeHygiene(unittest.TestCase):
    def test_manifest_schema_and_advanced_fields(self):
        manifest = json.loads((EMAIL_DIR / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["id"], "email")
        self.assertEqual(manifest["name"], "Email")
        self.assertEqual(manifest["version"], "1.1.0")
        self.assertEqual(manifest["category"], "productivity")
        self.assertEqual(manifest["icon"], "email")
        self.assertEqual(manifest["group"], "email")
        self.assertEqual(manifest["groupName"], "Email")
        self.assertEqual(manifest["language"], "python")
        self.assertEqual(manifest["command"], ["python3", "main.py"])
        self.assertEqual(
            manifest["capabilities"],
            ["inbox", "outbox", "mcp", "resources.context", "resources.media"],
        )
        self.assertEqual(manifest["setup"]["authType"], "credentials")
        self.assertTrue(manifest["setup"]["recommended"])
        self.assertEqual(len(manifest["setup"]["steps"]), 3)

        schema = manifest["configSchema"]
        self.assertEqual(schema["required"], ["emailAddress", "password"])
        props = schema["properties"]
        self.assertTrue(props["password"].get("x-secret"))
        self.assertFalse(props["emailAddress"].get("x-advanced", False))
        self.assertFalse(props["password"].get("x-advanced", False))

        expected_advanced = (
            "protocol",
            "username",
            "ewsUrl",
            "ewsAuth",
            "imapHost",
            "imapPort",
            "imapSecurity",
            "smtpHost",
            "smtpPort",
            "smtpSecurity",
            "folder",
            "includeSubfolders",
            "pollIntervalSec",
            "useIdle",
            "markSeen",
            "defaultRecipient",
            "caBundlePath",
            "maxBodyChars",
        )
        for key in expected_advanced:
            self.assertIn(key, props)
            self.assertTrue(props[key].get("x-advanced"), f"{key} must have x-advanced: true")

        self.assertEqual(email_mod.conn._mcp_server_name, "email")
        self.assertEqual(
            set(email_mod.conn._mcp_tools.keys()),
            {
                "email_list_folders",
                "email_search",
                "email_read",
                "email_send",
                "email_get_watch_folders",
                "email_set_watch_folders",
            },
        )

    def test_zero_cjk_characters_in_code_and_manifest(self):
        cjk_re = re.compile(r"[\u4e00-\u9fff\u3000-\u303f\uff00-\uffef]")
        for path in (
            EMAIL_DIR / "main.py",
            EMAIL_DIR / "ntlm.py",
            EMAIL_DIR / "ews.py",
            EMAIL_DIR / "autodiscover.py",
            Path(__file__).resolve(),
            Path(__file__).resolve().with_name("test_email_ews.py"),
        ):
            if not path.exists():
                continue
            text = path.read_text(encoding="utf-8")
            self.assertIsNone(cjk_re.search(text), f"Unexpected CJK character in {path}")
        # Base manifest fields (outside explicit i18n / x-i18n overlays) must remain canonical English.
        manifest = json.loads((EMAIL_DIR / "manifest.json").read_text(encoding="utf-8"))
        manifest.pop("i18n", None)
        for prop in manifest.get("configSchema", {}).get("properties", {}).values():
            if isinstance(prop, dict):
                prop.pop("x-i18n", None)
        self.assertIsNone(
            cjk_re.search(json.dumps(manifest, ensure_ascii=False)),
            "Unexpected CJK character in base email manifest fields",
        )

    def test_bilingual_readme_cross_links(self):
        zh = (EMAIL_DIR / "README.md").read_text(encoding="utf-8")
        en = (EMAIL_DIR / "README.en.md").read_text(encoding="utf-8")
        self.assertIn("README.en.md", zh[:300])
        self.assertIn("README.md", en[:300])

    def test_config_defaults_clamping_and_encoding_fallbacks(self):
        cfg_low = email_mod.EmailConfig.from_dict(
            {
                "emailAddress": "alice@example.com",
                "imapHost": "imap.example.com",
                "password": "secret",
                "pollIntervalSec": 1,
            }
        )
        self.assertEqual(cfg_low.username, "alice@example.com")
        self.assertEqual(cfg_low.poll_interval_sec, 10)
        self.assertEqual(cfg_low.imap_port, 993)
        self.assertEqual(cfg_low.imap_security, "ssl")
        self.assertTrue(cfg_low.use_idle)
        self.assertFalse(cfg_low.mark_seen)

        cfg_high = email_mod.EmailConfig.from_dict(
            {
                "emailAddress": "alice@example.com",
                "imapHost": "imap.example.com",
                "password": "secret",
                "pollIntervalSec": 99999,
            }
        )
        self.assertEqual(cfg_high.poll_interval_sec, 3600)

        # Verify Big5, Latin-1, explicit UTF-8 replace fallback (not latin-1 mojibake), and undeclared 8-bit fallback
        big5_text = "\u7e41\u9ad4\u4e2d\u6587"
        self.assertEqual(email_mod.decode_bytes_safe(big5_text.encode("big5"), "big5"), big5_text)
        latin_text = "Caf\u00e9"
        self.assertEqual(email_mod.decode_bytes_safe(latin_text.encode("latin-1"), "latin-1"), latin_text)
        self.assertEqual(email_mod.decode_bytes_safe(b"Caf\xe9", None), latin_text)
        replaced = email_mod.decode_bytes_safe(b"\xff\xfe\xfd", "utf-8")
        self.assertEqual(replaced, "\ufffd\ufffd\ufffd")

        # Verify password rejects CR, LF, and NUL
        for bad_pwd in ("pass\r\nINJECT", "pass\nline2", "pass\x00nul"):
            with self.assertRaises(ValueError):
                email_mod.EmailConfig.from_dict(
                    {
                        "emailAddress": "alice@example.com",
                        "imapHost": "imap.example.com",
                        "password": bad_pwd,
                    }
                )

    def test_html5_omitted_head_and_title_close_tags(self):
        html_no_head_close = (
            "<html><head><title>Hidden Title</title>"
            "<style>body{display:none}</style>"
            "<body><h1>Welcome</h1><p>Actual message body</p></body></html>"
        )
        out1 = email_mod.html_to_text(html_no_head_close)
        self.assertIn("Welcome", out1)
        self.assertIn("Actual message body", out1)
        self.assertNotIn("Hidden Title", out1)
        self.assertNotIn("display:none", out1)

        html_unclosed_title = "<html><head><title>Unclosed Title<body><p>Still Visible</p></body></html>"
        out2 = email_mod.html_to_text(html_unclosed_title)
        self.assertEqual(out2, "Still Visible")


class TestEmailConnectorE2E(unittest.TestCase):
    def setUp(self) -> None:
        self.imap = MockImapServer()
        self.smtp = MockSmtpServer()
        self.imap.start()
        self.smtp.start()
        self.kv_store: Dict[str, str] = {}
        self.pushed_events: List[Dict[str, Any]] = []
        self._orig_config = dict(email_mod.conn.config)
        email_mod.state_store.reset_for_tests()
        self._set_config()

    def tearDown(self) -> None:
        email_mod.conn.config = self._orig_config
        email_mod.state_store.reset_for_tests()
        self.imap.stop()
        self.smtp.stop()

    def _make_config(self, **overrides: Any) -> Dict[str, Any]:
        cfg: Dict[str, Any] = {
            "emailAddress": "bot@example.com",
            "imapHost": "127.0.0.1",
            "imapPort": self.imap.port,
            "imapSecurity": "none",
            "smtpHost": "127.0.0.1",
            "smtpPort": self.smtp.port,
            "smtpSecurity": "none",
            "password": "app-secret-1234",
            "folder": "INBOX",
            "pollIntervalSec": 10,
            "useIdle": True,
            "markSeen": False,
            "defaultRecipient": "owner@example.com",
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

        async def fake_report_status(*_args: Any, **_kwargs: Any) -> None:
            return None

        return (
            patch.object(email_mod.conn, "kv_get", new=AsyncMock(side_effect=fake_kv_get)),
            patch.object(email_mod.conn, "kv_set", new=AsyncMock(side_effect=fake_kv_set)),
            patch.object(email_mod.conn, "push_event", new=AsyncMock(side_effect=fake_push_event)),
            patch.object(email_mod.conn, "report_status", new=AsyncMock(side_effect=fake_report_status)),
        )

    # ---------- --check-config ----------

    def test_check_config_imap_and_smtp_success_and_failures(self):
        # 1) Direct + CLI subprocess success with both IMAP and SMTP
        cfg = self._make_config()
        code, res = email_mod.check_config_dict(cfg)
        self.assertEqual(code, 0)
        self.assertTrue(res["ok"])
        self.assertIn("IMAP", res["detail"])
        self.assertIn("SMTP", res["detail"])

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
        cli_out = json.loads(proc.stdout.strip())
        self.assertTrue(cli_out["ok"])

        # 2) IMAP-only (no smtpHost) -> ok read-only
        code_ro, res_ro = email_mod.check_config_dict(self._make_config(smtpHost=""))
        self.assertEqual(code_ro, 0)
        self.assertTrue(res_ro["ok"])
        self.assertIn("read-only", res_ro["detail"].lower())

        # 3) Bad IMAP password -> fail, password never leaked
        bad_pwd = "super-wrong-imap-secret-999"
        code_imap, res_imap = email_mod.check_config_dict(self._make_config(password=bad_pwd))
        self.assertEqual(code_imap, 1)
        self.assertFalse(res_imap["ok"])
        self.assertIn("IMAP", res_imap["error"])
        self.assertNotIn(bad_pwd, json.dumps(res_imap))

        # 4) IMAP succeeds, SMTP bad password -> fail, password never leaked
        self.smtp.password = "different-smtp-secret"
        code_smtp, res_smtp = email_mod.check_config_dict(self._make_config())
        self.assertEqual(code_smtp, 1)
        self.assertFalse(res_smtp["ok"])
        self.assertIn("SMTP", res_smtp["error"])
        self.assertNotIn("app-secret-1234", json.dumps(res_smtp))

        # 5) Missing required fields -> fail
        code_missing, res_missing = email_mod.check_config_dict({"emailAddress": "bot@example.com"})
        self.assertEqual(code_missing, 1)
        self.assertFalse(res_missing["ok"])

        # 6) Timeout split: IMAP-only vs IMAP+SMTP stays comfortably within daemon's 12s connectors.test budget
        self.assertEqual(email_mod._compute_check_config_imap_timeout(False), email_mod.CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC)
        self.assertEqual(email_mod._compute_check_config_imap_timeout(True), email_mod.CHECK_CONFIG_STEP_TIMEOUT_SEC)
        self.assertLessEqual(
            email_mod.CHECK_CONFIG_STEP_TIMEOUT_SEC + email_mod.CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC,
            10.0,
        )
        self.assertEqual(email_mod._compute_check_config_smtp_timeout(9.0), email_mod.CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC)
        self.assertEqual(email_mod._compute_check_config_smtp_timeout(3.2), 3.2)
        self.assertIsNone(email_mod._compute_check_config_smtp_timeout(0.2))
        self.assertIsNone(email_mod._compute_check_config_smtp_timeout(-1.0))

        seen_timeouts: List[Tuple[str, float]] = []
        orig_imap = email_mod.open_imap_connection
        orig_smtp = email_mod._open_smtp_connection
        self.smtp.password = "app-secret-1234"

        def tracked_imap(c: Any, *, timeout: float = 0.0, unbuffered: bool = False) -> Any:
            seen_timeouts.append(("imap", timeout))
            return orig_imap(c, timeout=timeout, unbuffered=unbuffered)

        def tracked_smtp(c: Any, *, timeout: float = 0.0) -> Any:
            seen_timeouts.append(("smtp", timeout))
            return orig_smtp(c, timeout=timeout)

        with patch.object(email_mod, "open_imap_connection", side_effect=tracked_imap), patch.object(
            email_mod, "_open_smtp_connection", side_effect=tracked_smtp
        ):
            code_both, res_both = email_mod.check_config_dict(self._make_config())
            self.assertEqual(code_both, 0, res_both)
            code_only, res_only = email_mod.check_config_dict(self._make_config(smtpHost=""))
            self.assertEqual(code_only, 0, res_only)

        self.assertEqual(seen_timeouts[0][0], "imap")
        self.assertEqual(seen_timeouts[0][1], email_mod.CHECK_CONFIG_STEP_TIMEOUT_SEC)
        self.assertEqual(seen_timeouts[1][0], "smtp")
        self.assertLessEqual(seen_timeouts[1][1], email_mod.CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC)
        self.assertGreaterEqual(seen_timeouts[1][1], email_mod.CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC)
        self.assertEqual(seen_timeouts[2], ("imap", email_mod.CHECK_CONFIG_IMAP_ONLY_TIMEOUT_SEC))

        # 7) Real hanging blackhole socket wall-clock watchdog: fails fast within phase budget with exact phase error
        blackhole = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        blackhole.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        blackhole.bind(("127.0.0.1", 0))
        blackhole.listen(4)
        bh_port = blackhole.getsockname()[1]
        accepted_conns: List[socket.socket] = []

        def _accept_and_stall() -> None:
            blackhole.settimeout(0.2)
            while not bh_stop.is_set():
                try:
                    c, _ = blackhole.accept()
                    accepted_conns.append(c)
                except socket.timeout:
                    continue
                except OSError:
                    break

        bh_stop = threading.Event()
        bh_thread = threading.Thread(target=_accept_and_stall, daemon=True)
        bh_thread.start()
        try:
            with patch.object(email_mod, "CHECK_CONFIG_TOTAL_TIMEOUT_SEC", 1.2), patch.object(
                email_mod, "CHECK_CONFIG_STEP_TIMEOUT_SEC", 0.4
            ), patch.object(email_mod, "CHECK_CONFIG_SMTP_MAX_TIMEOUT_SEC", 0.5), patch.object(
                email_mod, "CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC", 0.2
            ):
                # 7a) IMAP ok, SMTP hangs -> finishes well under total budget and blames SMTP specifically
                t0 = time.monotonic()
                code_bh_smtp, res_bh_smtp = email_mod.check_config_dict(
                    self._make_config(smtpPort=bh_port, smtpSecurity="none")
                )
                elapsed_smtp = time.monotonic() - t0
                self.assertEqual(code_bh_smtp, 1)
                self.assertFalse(res_bh_smtp["ok"])
                self.assertIn("SMTP", res_bh_smtp["error"])
                self.assertIn("timed out", res_bh_smtp["error"].lower())
                self.assertLess(elapsed_smtp, 1.5)

                # 7b) IMAP hangs -> finishes well under budget and blames IMAP specifically
                t1 = time.monotonic()
                code_bh_imap, res_bh_imap = email_mod.check_config_dict(
                    self._make_config(imapPort=bh_port, imapSecurity="none")
                )
                elapsed_imap = time.monotonic() - t1
                self.assertEqual(code_bh_imap, 1)
                self.assertFalse(res_bh_imap["ok"])
                self.assertIn("IMAP", res_bh_imap["error"])
                self.assertIn("timed out", res_bh_imap["error"].lower())
                self.assertLess(elapsed_imap, 1.5)

            # 7c) Exhausted total budget after IMAP finishes -> fails fast before starting SMTP
            smtp_called = []

            def slow_imap_ok(c: Any, *, timeout: float = 0.0, unbuffered: bool = False) -> Any:
                time.sleep(0.25)
                return orig_imap(c, timeout=timeout, unbuffered=unbuffered)

            def spy_smtp(c: Any, *, timeout: float = 0.0) -> Any:
                smtp_called.append(timeout)
                return orig_smtp(c, timeout=timeout)

            with patch.object(email_mod, "CHECK_CONFIG_TOTAL_TIMEOUT_SEC", 0.3), patch.object(
                email_mod, "CHECK_CONFIG_STEP_TIMEOUT_SEC", 1.0
            ), patch.object(email_mod, "CHECK_CONFIG_MIN_SMTP_TIMEOUT_SEC", 0.2), patch.object(
                email_mod, "open_imap_connection", side_effect=slow_imap_ok
            ), patch.object(email_mod, "_open_smtp_connection", side_effect=spy_smtp):
                code_exh, res_exh = email_mod.check_config_dict(self._make_config())
                self.assertEqual(code_exh, 1)
                self.assertFalse(res_exh["ok"])
                self.assertIn("SMTP", res_exh["error"])
                self.assertIn("budget", res_exh["error"].lower())
                self.assertEqual(smtp_called, [])

            # 7d) Non-220 SMTP connect banner (e.g. 421 Service unavailable) raises SMTPConnectError with banner text
            reject_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            reject_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            reject_srv.bind(("127.0.0.1", 0))
            reject_srv.listen(2)
            reject_port = reject_srv.getsockname()[1]

            def _send_421() -> None:
                reject_srv.settimeout(2.0)
                with contextlib.suppress(Exception):
                    c, _ = reject_srv.accept()
                    with c:
                        c.sendall(b"421 Service temporarily rejected by policy\r\n")

            rej_thread = threading.Thread(target=_send_421, daemon=True)
            rej_thread.start()
            try:
                code_421, res_421 = email_mod.check_config_dict(
                    self._make_config(smtpPort=reject_port, smtpSecurity="none")
                )
                self.assertEqual(code_421, 1)
                self.assertFalse(res_421["ok"])
                self.assertIn("SMTP", res_421["error"])
                self.assertIn("421", res_421["error"])
            finally:
                reject_srv.close()
                rej_thread.join(timeout=2.0)
        finally:
            bh_stop.set()
            blackhole.close()
            for sc in accepted_conns:
                with contextlib.suppress(Exception):
                    sc.close()
            bh_thread.join(timeout=2.0)

    # ---------- First-Start Baseline, UIDVALIDITY Reset, MIME, Threading, Self-Loop, Attachments ----------

    def test_baseline_sync_mime_encodings_threading_self_loop_and_seen_preservation(self):
        # Historical messages present BEFORE first start: must NEVER be pushed!
        for i in range(1, 4):
            self.imap.add_message(
                build_raw_email(
                    sender="old@example.com",
                    to="bot@example.com",
                    subject=f"Historical email #{i}",
                    body_text=f"Old content {i}",
                    message_id=f"<hist-{i}@example.com>",
                )
            )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                cfg = email_mod.load_active_config()
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)

                # First sync establishes baseline (UIDVALIDITY=1001, last_uid=3) with 0 events pushed.
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])
                self.assertEqual(email_mod.state_store.uidvalidity, "1001")
                self.assertEqual(email_mod.state_store.last_uid, 3)

                # Second sync with no new mail still pushes 0 events (RFC 3501 `4:*` quirk handled).
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])

                # 1) GB18030/GBK Chinese subject and body
                zh_subj_gbk = "\u6d4b\u8bd5GBK\u90ae\u4ef6\u4e3b\u9898"
                zh_body_gbk = "\u4f60\u597d\uff0c\u8fd9\u662fGB18030\u7f16\u7801\u6b63\u6587\u3002"
                uid_gbk = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject=zh_subj_gbk,
                        body_text=zh_body_gbk,
                        message_id="<gbk-1@example.com>",
                        charset="gb18030",
                    )
                )

                # 2) UTF-8 Chinese subject/body + attachments
                zh_subj_utf8 = "UTF-8 \u9879\u76ee\u62a5\u544a"
                zh_body_utf8 = "\u8bf7\u67e5\u6536\u9644\u4ef6\u4e2d\u7684\u6570\u636e\u3002"
                att_bytes = b"%PDF-1.4 mock report bytes"
                uid_utf8 = self.imap.add_message(
                    build_raw_email(
                        sender="Alice Chen <alice@example.com>",
                        to="bot@example.com",
                        subject=zh_subj_utf8,
                        body_text=zh_body_utf8,
                        message_id="<utf8-2@example.com>",
                        charset="utf-8",
                        attachments=[("report.pdf", "application/pdf", att_bytes)],
                    )
                )

                # 3) HTML-only fallback skipping <script> and <style>
                uid_html = self.imap.add_message(
                    build_raw_email(
                        sender="alerts@example.com",
                        to="bot@example.com",
                        subject="HTML Only Alert",
                        body_html=(
                            "<html><head><style>body{color:red}</style>"
                            "<script>alert('xss')</script></head>"
                            "<body><h1>Build Passed</h1><p>Line <b>One</b><br>Line Two</p></body></html>"
                        ),
                        message_id="<html-3@example.com>",
                    )
                )

                # 4) Thread reply with References + In-Reply-To
                uid_reply = self.imap.add_message(
                    build_raw_email(
                        sender="bob@example.com",
                        to="bot@example.com",
                        subject="Re: Original Thread",
                        body_text="Following up on this thread.",
                        message_id="<reply-4@example.com>",
                        in_reply_to="<mid-parent@example.com>",
                        references="<root-thread@example.com> <mid-parent@example.com>",
                    )
                )

                # 5) Self-loop email with X-Yi-Console-Bot: 1 -> MUST BE SKIPPED
                uid_bot_echo = self.imap.add_message(
                    build_raw_email(
                        sender="bot@example.com",
                        to="alice@example.com",
                        subject="Bot Outbound Copy",
                        body_text="Echoed into mailbox",
                        message_id="<bot-echo-5@example.com>",
                        extra_headers={"X-Yi-Console-Bot": "1"},
                    )
                )

                # 6) Email whose Message-ID is in our sent LRU -> MUST BE SKIPPED
                email_mod.state_store.record_sent_message_id("<sent-lru-6@example.com>")
                uid_lru_echo = self.imap.add_message(
                    build_raw_email(
                        sender="other@example.com",
                        to="bot@example.com",
                        subject="Sent LRU Copy",
                        body_text="Should be skipped via sent LRU",
                        message_id="<sent-lru-6@example.com>",
                    )
                )

                # 7) Owner emailing themselves from normal mail client (no X-Yi-Console-Bot) -> ALLOWED & addressed=True
                uid_self_owner = self.imap.add_message(
                    build_raw_email(
                        sender="bot@example.com",
                        to="bot@example.com",
                        subject="Note to self",
                        body_text="Summarize today's inbox",
                        message_id="<owner-self-7@example.com>",
                    )
                )

                await poller.sync_once_isolated(cfg)

                # Exactly 5 inbound events (GBK, UTF-8+att, HTML, Thread reply, Owner self-mail); 2 self-loops skipped.
                self.assertEqual(len(self.pushed_events), 5)
                by_id = {ev["event_id"]: ev for ev in self.pushed_events}
                self.assertNotIn("<bot-echo-5@example.com>", by_id)
                self.assertNotIn("<sent-lru-6@example.com>", by_id)

                # Verify GB18030 decoding
                ev_gbk = by_id["<gbk-1@example.com>"]
                self.assertIn(zh_subj_gbk, ev_gbk["text"])
                self.assertIn(zh_body_gbk, ev_gbk["text"])
                self.assertEqual(ev_gbk["channel_type"], "email")
                self.assertTrue(ev_gbk["is_thread_scoped"])

                # Verify UTF-8 + attachment metadata
                ev_utf8 = by_id["<utf8-2@example.com>"]
                self.assertIn(zh_subj_utf8, ev_utf8["text"])
                self.assertIn(zh_body_utf8, ev_utf8["text"])
                self.assertEqual(len(ev_utf8["attachments"]), 1)
                att = ev_utf8["attachments"][0]
                self.assertTrue(att["id"].startswith(f"{uid_utf8}:"))
                self.assertEqual(att["name"], "report.pdf")
                self.assertEqual(att["mimeType"], "application/pdf")
                self.assertEqual(att["size"], len(att_bytes))

                # Verify HTML stripping (no <style>/<script> leakage)
                ev_html = by_id["<html-3@example.com>"]
                self.assertIn("Build Passed", ev_html["text"])
                self.assertIn("Line One", ev_html["text"])
                self.assertIn("Line Two", ev_html["text"])
                self.assertNotIn("color:red", ev_html["text"])
                self.assertNotIn("alert('xss')", ev_html["text"])

                # Verify References thread correlation
                ev_reply = by_id["<reply-4@example.com>"]
                self.assertEqual(ev_reply["thread_id"], "email:root-thread@example.com")
                self.assertTrue(ev_reply["is_thread_scoped"])
                self.assertEqual(ev_reply["reply_to_id"], "<mid-parent@example.com>")

                # Verify owner self-email allowed & addressed=True
                ev_self = by_id["<owner-self-7@example.com>"]
                self.assertTrue(ev_self["addressed"])
                self.assertEqual(ev_self["sender_id"], "bot@example.com")

                # Verify NONE of the fetched messages were marked \Seen (markSeen=False, BODY.PEEK[])
                for uid in (uid_gbk, uid_utf8, uid_html, uid_reply, uid_bot_echo, uid_lru_echo, uid_self_owner):
                    m = self.imap.get_message(uid)
                    assert m is not None
                    self.assertNotIn(r"\Seen", m.flags, f"UID {uid} should NOT be marked \\Seen")

                # Verify cursor advanced past all UIDs including skipped self-loops
                self.assertEqual(email_mod.state_store.last_uid, uid_self_owner)

                # Verify markSeen=True marks newly fetched messages as \Seen
                self._set_config(markSeen=True)
                cfg_seen = email_mod.load_active_config()
                uid_mark = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Mark me seen",
                        body_text="Hello",
                        message_id="<mark-seen-8@example.com>",
                    )
                )
                await poller.sync_once_isolated(cfg_seen)
                m_seen = self.imap.get_message(uid_mark)
                assert m_seen is not None
                self.assertIn(r"\Seen", m_seen.flags)

                # Verify UIDVALIDITY change resets baseline cleanly, clears stale cached uids, and keeps thread reply metadata
                cached_before = email_mod.state_store.get_thread("email:root-thread@example.com")
                assert cached_before is not None
                self.assertIn("uids", cached_before)
                self.imap.reset_uidvalidity(2002)
                before_count = len(self.pushed_events)
                await poller.sync_once_isolated(cfg_seen)
                self.assertEqual(len(self.pushed_events), before_count)
                self.assertEqual(email_mod.state_store.uidvalidity, "2002")
                cached_after = email_mod.state_store.get_thread("email:root-thread@example.com")
                assert cached_after is not None
                self.assertNotIn("uids", cached_after)
                self.assertEqual(cached_after.get("replyTo"), "bob@example.com")

        asyncio.run(_run())

    # ---------- IMAP IDLE Push + Concurrent Isolated Connections + Fallback ----------

    def test_imap_idle_push_and_concurrent_isolated_mcp_calls(self):
        self.imap.add_message(
            build_raw_email(
                sender="seed@example.com",
                to="bot@example.com",
                subject="Baseline Seed",
                body_text="Already in inbox",
                message_id="<seed-1@example.com>",
            )
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store, idle_renew_sec=30.0)
                task = poller.start()
                try:
                    # Wait until dedicated poller connection has entered RFC 2177 IDLE.
                    entered = await asyncio.to_thread(self.imap.idle_entered_event.wait, 5.0)
                    self.assertTrue(entered, "Poller should enter IMAP IDLE")

                    # While poller is blocking in IDLE, run MCP tools concurrently on isolated short connections!
                    folders_res, search_res, read_res = await asyncio.gather(
                        email_mod.tool_list_folders({}),
                        email_mod.tool_search_emails({"subject": "Baseline"}),
                        email_mod.tool_read_email({"uid": 1}),
                    )
                    self.assertGreaterEqual(len(folders_res["folders"]), 3)
                    self.assertEqual(len(search_res["messages"]), 1)
                    self.assertEqual(read_res["subject"], "Baseline Seed")
                    # Verify multiple connections were genuinely active concurrently (strict isolation!).
                    self.assertGreaterEqual(self.imap.max_concurrent_connections, 2)

                    # Push a live email into MockImapServer -> triggers `* 2 EXISTS` -> poller wakes IDLE!
                    self.imap.add_message(
                        build_raw_email(
                            sender="live@example.com",
                            to="bot@example.com",
                            subject="Live IDLE Push",
                            body_text="Woke up via RFC 2177 IDLE!",
                            message_id="<idle-live-2@example.com>",
                        )
                    )
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and len(self.pushed_events) == 0:
                        await asyncio.sleep(0.05)

                    self.assertEqual(len(self.pushed_events), 1)
                    self.assertEqual(self.pushed_events[0]["event_id"], "<idle-live-2@example.com>")
                    self.assertIn("Woke up via RFC 2177 IDLE!", self.pushed_events[0]["text"])
                finally:
                    poller.stop()
                    try:
                        await asyncio.wait_for(task, timeout=5.0)
                    except (asyncio.CancelledError, asyncio.TimeoutError):
                        pass

        asyncio.run(_run())

    def test_imap_idle_renew_and_polling_fallback(self):
        self.imap.add_message(
            build_raw_email(
                sender="seed@example.com",
                to="bot@example.com",
                subject="Seed",
                body_text="Seed body",
                message_id="<seed-renew@example.com>",
            )
        )

        async def _run_renew():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # Short renew interval (1.0s min in imap_idle_wait) verifies DONE + re-IDLE cycle.
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store, idle_renew_sec=1.0)
                task = poller.start()
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and self.imap.idle_count < 2:
                        await asyncio.sleep(0.05)
                    self.assertGreaterEqual(self.imap.idle_count, 2)
                    self.assertGreaterEqual(self.imap.done_count, 1)
                finally:
                    poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

        asyncio.run(_run_renew())

        # Now verify rejected IDLE falls back cleanly to interval polling.
        self.imap.reject_idle = True
        email_mod.state_store.reset_for_tests()

        async def _run_fallback():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)
                task = poller.start()
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and not poller._idle_disabled_for_server:
                        await asyncio.sleep(0.05)
                    self.assertTrue(poller._idle_disabled_for_server)
                finally:
                    poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

        asyncio.run(_run_fallback())

    # ---------- SMTP Outbound (`on_outbox`) & Header Injection Defense ----------

    def test_outbox_reply_send_notify_confirm_and_header_injection(self):
        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # Seed thread cache as if an inbound email arrived.
                email_mod.state_store.load_from_json(None)
                email_mod.state_store.record_thread(
                    thread_id="email:root-abc@example.com",
                    root_id="<root-abc@example.com>",
                    message_id="<msg-2@example.com>",
                    references=["<root-abc@example.com>", "<msg-2@example.com>"],
                    subject="Quarterly Budget",
                    reply_to="alice@example.com",
                    sender="alice@example.com",
                    uid=10,
                    folder="INBOX",
                )

                # 1) action == "reply" sets In-Reply-To, References, Re: Subject, X-Yi-Console-Bot, records sent LRU
                ext_mid = await email_mod.handle_outbox(
                    {
                        "action": "reply",
                        "bot": {"id": "bot1", "name": "OpsBot"},
                        "target": {
                            "threadId": "email:root-abc@example.com",
                            "channelId": "alice@example.com",
                            "replyToId": "<msg-2@example.com>",
                        },
                        "payload": {"text": "Looks good, approved!"},
                    }
                )
                self.assertIsNotNone(ext_mid)
                self.assertTrue(email_mod.state_store.has_sent_message_id(ext_mid))
                self.assertEqual(len(self.smtp.sent_messages), 1)
                sent = self.smtp.sent_messages[-1]
                self.assertEqual(sent["rcpt_tos"], ["alice@example.com"])
                hdrs = sent["parsed"]
                self.assertEqual(hdrs["In-Reply-To"], "<msg-2@example.com>")
                self.assertEqual(hdrs["References"], "<root-abc@example.com> <msg-2@example.com>")
                self.assertEqual(hdrs["Subject"], "Re: Quarterly Budget")
                self.assertEqual(hdrs["X-Yi-Console-Bot"], "1")
                self.assertEqual(hdrs["Message-ID"], ext_mid)

                # 2) action == "notify" falls back to defaultRecipient, then emailAddress when unset
                await email_mod.handle_outbox(
                    {
                        "action": "notify",
                        "bot": {"id": "bot1", "name": "OpsBot"},
                        "target": {},
                        "payload": {"text": "Nightly backup finished."},
                    }
                )
                self.assertEqual(self.smtp.sent_messages[-1]["rcpt_tos"], ["owner@example.com"])
                self.assertIn("Notification", self.smtp.sent_messages[-1]["parsed"]["Subject"])

                self._set_config(defaultRecipient="")
                await email_mod.handle_outbox(
                    {
                        "action": "notify",
                        "bot": {"id": "bot1", "name": "OpsBot"},
                        "target": {},
                        "payload": {"text": "Fallback to self address."},
                    }
                )
                self.assertEqual(self.smtp.sent_messages[-1]["rcpt_tos"], ["bot@example.com"])
                self._set_config()

                # 3) action == "confirm" formats interaction details cleanly
                await email_mod.handle_outbox(
                    {
                        "action": "confirm",
                        "bot": {"id": "bot1", "name": "OpsBot"},
                        "target": {},
                        "payload": {
                            "text": "Approve deploy?",
                            "interaction": {
                                "interactionId": "int_42",
                                "title": "Deploy v2.0",
                                "summary": "Push release to production",
                                "options": [{"id": "allow_once", "label": "Approve"}],
                            },
                        },
                    }
                )
                conf_msg = self.smtp.sent_messages[-1]["parsed"]
                self.assertIn("Deploy v2.0", conf_msg["Subject"])
                self.assertIn("int_42", conf_msg.get_payload(decode=True).decode("utf-8"))

                sent_before_injections = len(self.smtp.sent_messages)

                # 4) Header injection attacks MUST raise OutboxError(disposition="permanent") and send NOTHING!
                injection_envelopes = [
                    # CRLF in channelId / To
                    {
                        "action": "send",
                        "target": {"channelId": "alice@example.com\r\nBcc: evil@attacker.com"},
                        "payload": {"text": "hi"},
                    },
                    # CRLF in Subject
                    {
                        "action": "send",
                        "target": {"channelId": "alice@example.com"},
                        "payload": {"text": "hi", "meta": {"subject": "Hello\r\nBcc: evil@attacker.com"}},
                    },
                    # LF in Cc
                    {
                        "action": "send",
                        "target": {"channelId": "alice@example.com"},
                        "payload": {"text": "hi", "meta": {"cc": "bob@example.com\nX-Evil: 1"}},
                    },
                    # NUL in In-Reply-To
                    {
                        "action": "reply",
                        "target": {"channelId": "alice@example.com", "replyToId": "<ok@example.com>\x00"},
                        "payload": {"text": "hi"},
                    },
                    # CRLF in References
                    {
                        "action": "reply",
                        "target": {"channelId": "alice@example.com"},
                        "payload": {
                            "text": "hi",
                            "meta": {"references": "<a@b.com>\r\nBcc: evil@attacker.com"},
                        },
                    },
                    # Whitespace-only CRLF in meta.to
                    {
                        "action": "send",
                        "target": {"channelId": "alice@example.com"},
                        "payload": {"text": "hi", "meta": {"to": "\r\n"}},
                    },
                    # Invalid email address
                    {
                        "action": "send",
                        "target": {"channelId": "not-an-email"},
                        "payload": {"text": "hi"},
                    },
                ]
                for env in injection_envelopes:
                    with self.assertRaises(OutboxError) as ctx:
                        await email_mod.handle_outbox(env)
                    self.assertEqual(ctx.exception.disposition, "permanent", f"Expected permanent for {env}")
                self.assertEqual(len(self.smtp.sent_messages), sent_before_injections)

                # 5) Missing smtpHost -> permanent OutboxError
                self._set_config(smtpHost="")
                with self.assertRaises(OutboxError) as ctx_no_smtp:
                    await email_mod.handle_outbox(
                        {"action": "send", "target": {"channelId": "alice@example.com"}, "payload": {"text": "hi"}}
                    )
                self.assertEqual(ctx_no_smtp.exception.disposition, "permanent")

                # 6) SMTP authentication error -> permanent OutboxError
                self._set_config(password="wrong-smtp-pass")
                with self.assertRaises(OutboxError) as ctx_auth:
                    await email_mod.handle_outbox(
                        {"action": "send", "target": {"channelId": "alice@example.com"}, "payload": {"text": "hi"}}
                    )
                self.assertEqual(ctx_auth.exception.disposition, "permanent")
                self.assertNotIn("wrong-smtp-pass", str(ctx_auth.exception))

                # 7) SMTP transient 4xx error -> retryable OutboxError
                self._set_config()
                self.smtp.forced_data_error = "451 4.7.0 Temporary rate limit"
                with self.assertRaises(OutboxError) as ctx_4xx:
                    await email_mod.handle_outbox(
                        {"action": "send", "target": {"channelId": "alice@example.com"}, "payload": {"text": "hi"}}
                    )
                self.assertEqual(ctx_4xx.exception.disposition, "retryable")
                self.smtp.forced_data_error = None

                # 8) SMTP connection refused -> retryable OutboxError
                sock_tmp = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                sock_tmp.bind(("127.0.0.1", 0))
                closed_port = sock_tmp.getsockname()[1]
                sock_tmp.close()
                self._set_config(smtpPort=closed_port)
                with self.assertRaises(OutboxError) as ctx_conn:
                    await email_mod.handle_outbox(
                        {"action": "send", "target": {"channelId": "alice@example.com"}, "payload": {"text": "hi"}}
                    )
                self.assertEqual(ctx_conn.exception.disposition, "retryable")

        asyncio.run(_run())

    # ---------- Resources: context/read & media/fetch ----------

    def test_context_read_and_media_fetch_with_size_cap(self):
        uid1 = self.imap.add_message(
            build_raw_email(
                sender="alice@example.com",
                to="bot@example.com",
                subject="Release Plan",
                body_text="Message 1 in thread",
                message_id="<rel-root@example.com>",
            )
        )
        small_bytes = b"hello attachment bytes!"
        uid2 = self.imap.add_message(
            build_raw_email(
                sender="bob@example.com",
                to="bot@example.com",
                subject="Re: Release Plan",
                body_text="Message 2 with attachment",
                message_id="<rel-reply@example.com>",
                in_reply_to="<rel-root@example.com>",
                references="<rel-root@example.com>",
                attachments=[("notes.txt", "text/plain", small_bytes)],
            )
        )
        # Unrelated email (must NOT appear in context/read for rel-root thread)
        self.imap.add_message(
            build_raw_email(
                sender="carol@example.com",
                to="bot@example.com",
                subject="Unrelated",
                body_text="Different topic",
                message_id="<other-99@example.com>",
            )
        )
        # Oversized attachment (> 5.5 MiB raw cap)
        oversize_bytes = b"A" * (email_mod.MAX_INLINE_MEDIA_BYTES + 1024)
        uid_big = self.imap.add_message(
            build_raw_email(
                sender="dave@example.com",
                to="bot@example.com",
                subject="Big File",
                body_text="Too large for inline base64",
                message_id="<big-att@example.com>",
                attachments=[("huge.bin", "application/octet-stream", oversize_bytes)],
            )
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # context/read finds both thread messages via IMAP HEADER search (even with empty KV cache!)
                ctx_res = await email_mod.handle_context(
                    {"botId": "bot1", "threadId": "email:rel-root@example.com", "limit": 10}
                )
                msgs = ctx_res["messages"]
                self.assertEqual([m["id"] for m in msgs], ["<rel-root@example.com>", "<rel-reply@example.com>"])
                self.assertIn("Message 1 in thread", msgs[0]["text"])
                self.assertIn("Message 2 with attachment", msgs[1]["text"])
                self.assertEqual(len(msgs[1]["attachments"]), 1)
                att_ref = msgs[1]["attachments"][0]["id"]
                self.assertTrue(att_ref.startswith(f"{uid2}:"))

                # media/fetch valid attachment
                media_res = await email_mod.handle_media({"botId": "bot1", "fetchRef": att_ref})
                self.assertEqual(base64.b64decode(media_res["dataBase64"]), small_bytes)
                self.assertEqual(media_res["mimeType"], "text/plain")
                self.assertEqual(media_res["fileName"], "notes.txt")
                self.assertEqual(media_res["size"], len(small_bytes))

                # media/fetch > 5.5 MiB MUST be rejected
                big_read = await email_mod.tool_read_email({"uid": uid_big})
                big_ref = big_read["attachments"][0]["id"]
                with self.assertRaises(ValueError) as ctx_big:
                    await email_mod.handle_media({"botId": "bot1", "fetchRef": big_ref})
                self.assertIn("exceeds limit", str(ctx_big.exception))

                # Neither context/read nor media/fetch marks messages \Seen
                for uid in (uid1, uid2, uid_big):
                    m = self.imap.get_message(uid)
                    assert m is not None
                    self.assertNotIn(r"\Seen", m.flags)

        asyncio.run(_run())

    # ---------- MCP Tools (email_list_folders, email_search, email_read, email_send) ----------

    def test_all_four_mcp_tools_and_search_injection_sanitization(self):
        uid_old = self.imap.add_message(
            build_raw_email(
                sender="alice@example.com",
                to="bot@example.com",
                subject="Invoice January",
                body_text="Amount due: $100",
                message_id="<inv-1@example.com>",
            ),
            seen=True,
            internal_date=datetime(2026, 1, 15, 10, 0, tzinfo=timezone.utc),
        )
        uid_new = self.imap.add_message(
            build_raw_email(
                sender="bob@example.com",
                to="bot@example.com",
                subject="Urgent Deployment Notice",
                body_text="Please review production changelog.",
                message_id="<dep-2@example.com>",
                attachments=[("changelog.md", "text/markdown", b"# v2.0\n- fixed bug")],
            ),
            seen=False,
            internal_date=datetime(2026, 12, 20, 10, 0, tzinfo=timezone.utc),
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 1) email_list_folders
                folders_out = await email_mod.tool_list_folders({})
                names = [f["name"] for f in folders_out["folders"]]
                display_names = [f["displayName"] for f in folders_out["folders"]]
                self.assertIn("INBOX", names)
                self.assertIn("Sent", names)
                self.assertIn("\u91cd\u8981", display_names)

                # 2) email_search (unseen + since + from + subject + query)
                s_unseen = await email_mod.tool_search_emails({"unseen": True, "since": "2026-12-01"})
                self.assertEqual([m["uid"] for m in s_unseen["messages"]], [uid_new])

                s_from = await email_mod.tool_search_emails({"from": "alice@example.com", "query": "$100"})
                self.assertEqual([m["uid"] for m in s_from["messages"]], [uid_old])

                # Injection in search terms: quotes escaped safely; CRLF rejected outright
                self.imap.search_commands.clear()
                s_inj = await email_mod.tool_search_emails({"subject": 'foo" OR ALL ('})
                self.assertEqual(s_inj["messages"], [])
                self.assertTrue(self.imap.search_commands)
                self.assertIn(r'SUBJECT "foo\" OR ALL ("', self.imap.search_commands[-1])

                with self.assertRaises(ValueError):
                    await email_mod.tool_search_emails({"from": "alice@example.com\r\nA999 LOGOUT"})
                with self.assertRaises(ValueError):
                    await email_mod.tool_search_emails({"since": "not-a-date"})

                # 3) email_read (uses BODY.PEEK[], does not set \Seen; accepts both uid and itemId)
                r_out = await email_mod.tool_read_email({"uid": uid_new})
                self.assertEqual(r_out["subject"], "Urgent Deployment Notice")
                self.assertEqual(r_out["itemId"], str(uid_new))
                self.assertIn("production changelog", r_out["body"])
                self.assertEqual(len(r_out["attachments"]), 1)
                self.assertEqual(r_out["attachments"][0]["name"], "changelog.md")
                r_by_item = await email_mod.tool_read_email({"itemId": str(uid_new)})
                self.assertEqual(r_by_item["uid"], uid_new)
                self.assertEqual(r_by_item["subject"], "Urgent Deployment Notice")
                m_new = self.imap.get_message(uid_new)
                assert m_new is not None
                self.assertNotIn(r"\Seen", m_new.flags)

                # 4) email_send (sends via SMTP, records sent LRU, rejects CRLF header injection)
                send_out = await email_mod.tool_send_email(
                    {
                        "to": "bob@example.com",
                        "cc": "alice@example.com",
                        "subject": "Re: Urgent Deployment Notice",
                        "body": "Reviewed and approved.",
                        "reply_to_message_id": "<dep-2@example.com>",
                    }
                )
                self.assertTrue(send_out["sent"])
                self.assertTrue(email_mod.state_store.has_sent_message_id(send_out["messageId"]))
                sent_rec = self.smtp.sent_messages[-1]
                self.assertEqual(sent_rec["rcpt_tos"], ["bob@example.com", "alice@example.com"])
                self.assertEqual(sent_rec["parsed"]["In-Reply-To"], "<dep-2@example.com>")
                self.assertEqual(sent_rec["parsed"]["X-Yi-Console-Bot"], "1")

                with self.assertRaises(ValueError):
                    await email_mod.tool_send_email(
                        {
                            "to": "bob@example.com\r\nBcc: evil@attacker.com",
                            "subject": "Test",
                            "body": "Nope",
                        }
                    )
                with self.assertRaises(ValueError):
                    await email_mod.tool_send_email(
                        {
                            "to": "bob@example.com",
                            "subject": "Test",
                            "body": "Nope",
                            "reply_to_message_id": "\r\n",
                        }
                    )

        asyncio.run(_run())

    # ---------- Bounded KV State Trimming (< 32 KiB) ----------

    def test_kv_state_strictly_bounded_under_32_kib(self):
        store = email_mod.EmailStateStore()
        store.folder = "INBOX"
        store.uidvalidity = "99999"
        store.last_uid = 4242

        for i in range(400):
            store.record_sent_message_id(f"<sent-very-long-identifier-{i:04d}-{'x' * 60}@example.com>")
        for i in range(300):
            store.record_thread(
                thread_id=f"email:thread-root-{i:04d}@example.com",
                root_id=f"<thread-root-{i:04d}@example.com>",
                message_id=f"<thread-msg-{i:04d}@example.com>",
                references=[f"<ref-{i:04d}-{j}@example.com>" for j in range(15)],
                subject=f"Long subject line #{i} " + ("S" * 300),
                reply_to=f"sender{i}@example.com",
                sender=f"sender{i}@example.com",
                uid=1000 + i,
                folder="INBOX",
            )

        serialized = store.serialize()
        raw_len = len(serialized.encode("utf-8"))
        self.assertLessEqual(raw_len, email_mod.MAX_KV_STATE_BYTES)
        self.assertLess(raw_len, 32 * 1024)

        reloaded = email_mod.EmailStateStore()
        reloaded.load_from_json(serialized)
        # Cursor preserved intact
        self.assertEqual(reloaded.folder, "INBOX")
        self.assertEqual(reloaded.uidvalidity, "99999")
        self.assertEqual(reloaded.last_uid, 4242)
        # Newest entries retained, oldest evicted
        self.assertTrue(reloaded.has_sent_message_id(f"<sent-very-long-identifier-0399-{'x' * 60}@example.com>"))
        self.assertFalse(reloaded.has_sent_message_id(f"<sent-very-long-identifier-0000-{'x' * 60}@example.com>"))
        self.assertIsNotNone(reloaded.get_thread("email:thread-root-0299@example.com"))
        self.assertIsNone(reloaded.get_thread("email:thread-root-0000@example.com"))
        # Per-thread references capped
        latest_thread = reloaded.get_thread("email:thread-root-0299@example.com")
        assert latest_thread is not None
        self.assertLessEqual(len(latest_thread["references"]), email_mod.MAX_REFS_PER_THREAD)

    # ---------- Audit Regression Tests (Blocker #1, Major #2-#4, Minor #8 Polling E2E) ----------

    def test_unbuffered_imap_reads_large_multipacket_email_and_detects_eof(self):
        # Baseline seed message
        self.imap.add_message(
            build_raw_email(
                sender="seed@example.com",
                to="bot@example.com",
                subject="Seed",
                body_text="Seed",
                message_id="<seed-big@example.com>",
            )
        )

        # Build a > 40 KiB multiline email sent in 1024-byte TCP chunks over unbuffered IMAP socket.
        lines = ["BEGIN-LARGE-EMAIL"] + [f"Line {i:04d}: " + ("X" * 60) for i in range(600)] + ["END-LARGE-EMAIL"]
        large_body = "\n".join(lines)
        self.assertGreater(len(large_body.encode("utf-8")), 40_000)

        async def _run():
            self._set_config(maxBodyChars=60000)
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                cfg = email_mod.load_active_config()
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg)
                self.assertEqual(self.pushed_events, [])

                self.imap.fetch_chunk_size = 1024
                self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Large Multi-Packet Email",
                        body_text=large_body,
                        message_id="<large-multipacket@example.com>",
                    )
                )
                await poller.sync_once_isolated(cfg)
                self.assertEqual(len(self.pushed_events), 1)
                ev = self.pushed_events[0]
                self.assertIn("BEGIN-LARGE-EMAIL", ev["text"])
                self.assertIn("END-LARGE-EMAIL", ev["text"])
                self.assertIn("Line 0599:", ev["text"])

                # Premature EOF during literal read must raise IMAP4.abort rather than truncating silently.
                self.imap.fetch_chunk_size = None
                self.imap.truncate_fetch_after = 512
                self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Truncated Email",
                        body_text=large_body,
                        message_id="<truncated-eof@example.com>",
                    )
                )
                with self.assertRaises(email_mod.imaplib.IMAP4.abort):
                    await poller.sync_once_isolated(cfg)
                # Verify truncated email was NOT pushed and cursor did NOT skip past it.
                self.assertEqual(len(self.pushed_events), 1)

        asyncio.run(_run())

    def test_imap_auth_error_never_leaks_password_across_mcp_and_resources(self):
        self.imap.echo_bad_password = True
        leaked_secret = "ultra-secret-password-98765"
        self._set_config(password=leaked_secret)

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                for coro in (
                    email_mod.tool_list_folders({}),
                    email_mod.tool_search_emails({}),
                    email_mod.tool_read_email({"uid": 1}),
                    email_mod.handle_context({"botId": "bot1", "threadId": "email:x@example.com"}),
                    email_mod.handle_media({"botId": "bot1", "fetchRef": "1:1"}),
                ):
                    with self.assertRaises(Exception) as ctx:
                        await coro
                    err_text = str(ctx.exception)
                    self.assertNotIn(leaked_secret, err_text)
                    self.assertIn("***", err_text)

        asyncio.run(_run())

    def test_transient_kv_get_failure_preserves_persisted_state(self):
        self.imap.add_message(
            build_raw_email(
                sender="alice@example.com",
                to="bot@example.com",
                subject="Already Processed",
                body_text="UID 1 already seen",
                message_id="<already-1@example.com>",
            )
        )
        self.imap.add_message(
            build_raw_email(
                sender="alice@example.com",
                to="bot@example.com",
                subject="Brand New",
                body_text="UID 2 is new",
                message_id="<new-2@example.com>",
            )
        )

        # Pre-seed persisted KV state with cursor at UID 1 + sent LRU + thread cache.
        seed_store = email_mod.EmailStateStore()
        seed_store.folder = "INBOX"
        seed_store.uidvalidity = "1001"
        seed_store.last_uid = 1
        seed_store.record_sent_message_id("<persisted-sent@example.com>")
        seed_store.record_thread(
            thread_id="email:persisted-thread@example.com",
            root_id="<persisted-thread@example.com>",
            message_id="<persisted-thread@example.com>",
            subject="Persisted Thread",
            reply_to="alice@example.com",
            uid=1,
            folder="INBOX",
        )
        persisted_json = seed_store.serialize()
        self.kv_store[email_mod.KV_STATE_KEY] = persisted_json

        fail_kv = {"fail": True}

        async def flaky_kv_get(key: str) -> Optional[str]:
            if fail_kv["fail"]:
                raise RuntimeError("transient YCP kv/get timeout")
            return self.kv_store.get(key)

        async def fake_kv_set(key: str, val: Optional[str]) -> None:
            if val is None:
                self.kv_store.pop(key, None)
            else:
                self.kv_store[key] = val

        async def fake_push_event(**kwargs: Any) -> Dict[str, Any]:
            self.pushed_events.append(kwargs)
            return {"results": [{"status": "accepted"}]}

        async def _run():
            with patch.object(email_mod.conn, "kv_get", new=AsyncMock(side_effect=flaky_kv_get)), \
                 patch.object(email_mod.conn, "kv_set", new=AsyncMock(side_effect=fake_kv_set)), \
                 patch.object(email_mod.conn, "push_event", new=AsyncMock(side_effect=fake_push_event)):
                cfg = email_mod.load_active_config()
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)

                # Transient kv/get failure during poller sync must propagate and NOT clobber KV state.
                with self.assertRaises(RuntimeError):
                    await poller.sync_once_isolated(cfg)
                self.assertFalse(email_mod.state_store._loaded)
                self.assertEqual(self.kv_store[email_mod.KV_STATE_KEY], persisted_json)

                # Transient kv/get failure during handle_outbox must nack as retryable and NOT clobber KV state.
                with self.assertRaises(OutboxError) as ctx_out:
                    await email_mod.handle_outbox(
                        {
                            "action": "reply",
                            "target": {"threadId": "email:persisted-thread@example.com"},
                            "payload": {"text": "Replying"},
                        }
                    )
                self.assertEqual(ctx_out.exception.disposition, "retryable")
                self.assertEqual(self.kv_store[email_mod.KV_STATE_KEY], persisted_json)
                self.assertEqual(len(self.smtp.sent_messages), 0)

                # Once kv/get recovers, state loads cleanly: UID 1 is skipped, UID 2 ingested, LRU & thread retained.
                fail_kv["fail"] = False
                await poller.sync_once_isolated(cfg)
                self.assertTrue(email_mod.state_store._loaded)
                self.assertEqual([ev["event_id"] for ev in self.pushed_events], ["<new-2@example.com>"])
                self.assertTrue(email_mod.state_store.has_sent_message_id("<persisted-sent@example.com>"))
                self.assertIsNotNone(email_mod.state_store.get_thread("email:persisted-thread@example.com"))

        asyncio.run(_run())

    def test_readonly_folder_and_non_default_folder_attachment_fetch_ref(self):
        ro_att = b"readonly-folder-attachment-payload"
        uid_ro = self.imap.add_message(
            build_raw_email(
                sender="shared@example.com",
                to="bot@example.com",
                subject="Shared ReadOnly Mail",
                body_text="Inside read-only folder",
                message_id="<ro-1@example.com>",
                attachments=[("spec.txt", "text/plain", ro_att)],
            ),
            folder="Shared/ReadOnly",
        )
        arch_att = b"archive-folder-pdf-content"
        uid_arch = self.imap.add_message(
            build_raw_email(
                sender="archive@example.com",
                to="bot@example.com",
                subject="Archived Report",
                body_text="Stored in Archive/2026",
                message_id="<arch-1@example.com>",
                attachments=[("archived.pdf", "application/pdf", arch_att)],
            ),
            folder="Archive/2026",
        )

        # 1) Read-only folder works with check_config, ImapPoller (markSeen=False), search, read, context, media.
        ro_cfg = self._set_config(folder="Shared/ReadOnly", markSeen=False)
        code, res = email_mod.check_config_dict(ro_cfg)
        self.assertEqual(code, 0, res)
        self.assertTrue(res["ok"])

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                cfg_ro = email_mod.load_active_config()
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg_ro)
                self.assertEqual(email_mod.state_store.last_uid, uid_ro)

                s_ro = await email_mod.tool_search_emails({"subject": "Shared ReadOnly"})
                self.assertEqual([m["uid"] for m in s_ro["messages"]], [uid_ro])

                r_ro = await email_mod.tool_read_email({"uid": uid_ro})
                self.assertEqual(r_ro["attachments"][0]["fetchRef"], f"{uid_ro}:2")

                ctx_ro = await email_mod.handle_context({"botId": "bot1", "threadId": "email:ro-1@example.com"})
                self.assertEqual(len(ctx_ro["messages"]), 1)

                m_ro = await email_mod.handle_media({"botId": "bot1", "fetchRef": r_ro["attachments"][0]["fetchRef"]})
                self.assertEqual(base64.b64decode(m_ro["dataBase64"]), ro_att)

                # 2) Reading from a non-default folder ("Archive/2026" while cfg.folder=="INBOX") emits folder-qualified fetchRef.
                self._set_config(folder="INBOX")
                r_arch = await email_mod.tool_read_email({"uid": uid_arch, "folder": "Archive/2026"})
                att_arch = r_arch["attachments"][0]
                self.assertEqual(att_arch["id"], f"{uid_arch}:2")
                self.assertEqual(att_arch["fetchRef"], f"Archive/2026|{uid_arch}:2")

                m_arch = await email_mod.handle_media({"botId": "bot1", "fetchRef": att_arch["fetchRef"]})
                self.assertEqual(base64.b64decode(m_arch["dataBase64"]), arch_att)
                self.assertEqual(m_arch["fileName"], "archived.pdf")

        asyncio.run(_run())

    def test_polling_mode_e2e_ingestion_when_idle_unsupported(self):
        poll_imap = MockImapServer(support_idle=False)
        poll_imap.start()
        try:
            poll_imap.add_message(
                build_raw_email(
                    sender="seed@example.com",
                    to="bot@example.com",
                    subject="Poll Baseline",
                    body_text="Existing message",
                    message_id="<poll-seed@example.com>",
                )
            )
            self._set_config(imapPort=poll_imap.port, useIdle=True)

            async def _run():
                p1, p2, p3, p4 = self._patch_ycp()
                with p1, p2, p3, p4:
                    poller = email_mod.ImapPoller(
                        email_mod.conn,
                        email_mod.state_store,
                        poll_interval_override_sec=0.15,
                    )
                    task = poller.start()
                    try:
                        # Wait for baseline sync to finish.
                        deadline = time.monotonic() + 5.0
                        while time.monotonic() < deadline and email_mod.state_store.last_uid < 1:
                            await asyncio.sleep(0.05)
                        self.assertEqual(email_mod.state_store.last_uid, 1)
                        self.assertEqual(self.pushed_events, [])
                        self.assertEqual(poll_imap.idle_count, 0)

                        # Deliver a new email; polling cycle must ingest it without IDLE.
                        poll_imap.add_message(
                            build_raw_email(
                                sender="poll-user@example.com",
                                to="bot@example.com",
                                subject="Polling Mode Delivery",
                                body_text="Fetched via interval poll!",
                                message_id="<poll-live-2@example.com>",
                            )
                        )
                        deadline = time.monotonic() + 5.0
                        while time.monotonic() < deadline and len(self.pushed_events) == 0:
                            await asyncio.sleep(0.05)

                        self.assertEqual(len(self.pushed_events), 1)
                        self.assertEqual(self.pushed_events[0]["event_id"], "<poll-live-2@example.com>")
                        self.assertIn("Fetched via interval poll!", self.pushed_events[0]["text"])
                        self.assertEqual(poll_imap.idle_count, 0)
                    finally:
                        poller.stop()
                        await asyncio.wait_for(task, timeout=5.0)

            asyncio.run(_run())
        finally:
            poll_imap.stop()

    def test_netease_rfc2971_imap_id_command_sent_after_login(self):
        self.imap.support_id = True
        self.imap.id_commands.clear()
        self.imap.add_message(
            build_raw_email(
                sender="sender@163.com",
                to="bot@example.com",
                subject="NetEase ID Test",
                body_text="Works cleanly with RFC 2971 ID",
                message_id="<id-test-1@163.com>",
            )
        )
        cfg = self._make_config()
        code, res = email_mod.check_config_dict(cfg)
        self.assertEqual(code, 0, res)
        self.assertGreaterEqual(len(self.imap.id_commands), 1)
        self.assertIn("YiConsole", self.imap.id_commands[0])

    def test_imap_watch_folders_multi_folder_subfolders_noselect_and_idle_hot_reload(self):
        # Comma-separated folder config check_config verifies every configured folder
        code_ok, res_ok = email_mod.check_config_dict(self._make_config(folder="INBOX, Archive/2026"))
        self.assertEqual(code_ok, 0, res_ok)
        self.assertIn("folders=INBOX, Archive/2026", res_ok["detail"])

        code_bad, res_bad = email_mod.check_config_dict(self._make_config(folder="INBOX, MissingFolder"))
        self.assertEqual(code_bad, 1)
        self.assertIn("MissingFolder", res_bad["error"])

        # Seed historical emails BEFORE starting poller (must NOT flood!)
        self.imap.add_message(
            build_raw_email(
                sender="seed@example.com",
                to="bot@example.com",
                subject="Old Inbox Seed",
                body_text="Historical inbox",
                message_id="<imap-seed-inbox@example.com>",
            ),
            folder="INBOX",
        )
        self.imap.add_message(
            build_raw_email(
                sender="seed@example.com",
                to="bot@example.com",
                subject="Old Archive Seed",
                body_text="Historical archive",
                message_id="<imap-seed-arch@example.com>",
            ),
            folder="Archive/2026",
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 1) \Noselect container rejected without include_subfolders, allowed with include_subfolders=True!
                with self.assertRaises(ValueError) as ctx_ns:
                    await email_mod.tool_set_watch_folders({"mode": "replace", "folders": ["[Container]"], "include_subfolders": False})
                self.assertIn("Noselect", str(ctx_ns.exception))

                res_ns = await email_mod.tool_set_watch_folders({
                    "mode": "replace",
                    "folders": ["[Container]"],
                    "include_subfolders": True,
                })
                self.assertEqual(res_ns["effectiveFolders"], ["[Container]/Alerts"])

                # Subfolder expansion + exclusion on Archive
                res_arch = await email_mod.tool_set_watch_folders({
                    "mode": "replace",
                    "folders": ["Archive"],
                    "include_subfolders": True,
                    "exclude_folders": ["Archive/2025"],
                })
                self.assertEqual(res_arch["effectiveFolders"], ["Archive", "Archive/2026"])

                # Reset back to INBOX default before starting live IDLE poller
                await email_mod.tool_set_watch_folders({"mode": "reset"})

                # 2) Live ImapPoller blocked in RFC 2177 IDLE (30s renew): adding Archive/2026 wakes IDLE immediately!
                self.imap.idle_entered_event.clear()
                live_poller = email_mod.ImapPoller(
                    email_mod.conn,
                    email_mod.state_store,
                    idle_renew_sec=30.0,
                    poll_interval_override_sec=0.1,
                )
                task = live_poller.start()
                try:
                    entered = await asyncio.to_thread(self.imap.idle_entered_event.wait, 5.0)
                    self.assertTrue(entered, "Single-folder IMAP poller must enter IDLE")
                    done_before = self.imap.done_count

                    t0 = time.monotonic()
                    res_add = await email_mod.tool_set_watch_folders({"mode": "add", "folders": ["Archive/2026"]})
                    self.assertEqual(res_add["effectiveFolders"], ["INBOX", "Archive/2026"])

                    # Wait for IDLE DONE + baseline of Archive/2026 (should happen in < 2s, NOT 30s!)
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and (
                        self.imap.done_count <= done_before
                        or email_mod.state_store.get_imap_cursor("Archive/2026")[0] is None
                    ):
                        await asyncio.sleep(0.03)
                    self.assertLess(time.monotonic() - t0, 4.0)
                    self.assertGreater(self.imap.done_count, done_before)
                    self.assertEqual(self.pushed_events, [], "Newly added Archive/2026 must baseline without flooding")

                    # Deliver a new email with attachment into Archive/2026 -> ingested with folder-qualified fetchRef!
                    att_payload = b"multi-folder-imap-attachment"
                    self.imap.add_message(
                        build_raw_email(
                            sender="ops@example.com",
                            to="bot@example.com",
                            subject="Archive Alert",
                            body_text="Delivered to Archive/2026",
                            message_id="<imap-arch-live@example.com>",
                            attachments=[("alert.txt", "text/plain", att_payload)],
                        ),
                        folder="Archive/2026",
                    )
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and len(self.pushed_events) == 0:
                        await asyncio.sleep(0.03)
                    self.assertEqual(len(self.pushed_events), 1)
                    ev = self.pushed_events[0]
                    self.assertEqual(ev["event_id"], "<imap-arch-live@example.com>")
                    self.assertEqual(ev["meta"]["folder"], "Archive/2026")
                    self.assertTrue(ev["attachments"][0]["fetchRef"].startswith("Archive/2026|"))

                    # media/fetch and context/read work seamlessly on the non-INBOX email!
                    med = await email_mod.handle_media({"fetchRef": ev["attachments"][0]["fetchRef"]})
                    self.assertEqual(base64.b64decode(med["dataBase64"]), att_payload)
                    ctx = await email_mod.handle_context({"threadId": ev["thread_id"], "limit": 5})
                    self.assertEqual(len(ctx["messages"]), 1)
                    self.assertIn("Delivered to Archive/2026", ctx["messages"][0]["text"])

                    # Resetting back to single folder (INBOX) seamlessly re-enters RFC 2177 IDLE!
                    idle_before_reset = self.imap.idle_count
                    await email_mod.tool_set_watch_folders({"mode": "reset"})
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline and self.imap.idle_count <= idle_before_reset:
                        await asyncio.sleep(0.03)
                    self.assertGreater(self.imap.idle_count, idle_before_reset)
                finally:
                    live_poller.stop()
                    await asyncio.wait_for(task, timeout=5.0)

        asyncio.run(_run())

    def test_imap_review_regressions_reply_folder_preservation_ampersand_utf7_and_noselect_check_config(self):
        # 1) Minor #11: check_config accepts \Noselect container when includeSubfolders=True, rejects when False
        code_ns_fail, _ = email_mod.check_config_dict(
            self._make_config(folder="[Container]", includeSubfolders=False)
        )
        self.assertEqual(code_ns_fail, 1)
        code_ns_ok, res_ns_ok = email_mod.check_config_dict(
            self._make_config(folder="[Container]", includeSubfolders=True)
        )
        self.assertEqual(code_ns_ok, 0, res_ns_ok)

        # 2) Major #4: ASCII folder name containing '&' ("R&D" -> wire "R&-D") works across quote/select/watch/read
        self.assertEqual(email_mod.quote_imap_mailbox("R&D"), '"R&-D"')
        self.assertEqual(email_mod.quote_imap_mailbox("R&-D"), '"R&-D"')
        rd_wire = email_mod.encode_imap_utf7("R&D")
        self.assertEqual(rd_wire, "R&-D")

        # Put an unrelated email at UID 1 in INBOX, and a target thread at UID 1 in Archive/2026!
        self.imap.add_message(
            build_raw_email(
                sender="unrelated@example.com",
                to="bot@example.com",
                subject="SECRET UNRELATED INBOX UID 1",
                body_text="Must NEVER leak into Archive/2026 thread context!",
                message_id="<unrelated-inbox-1@example.com>",
            ),
            folder="INBOX",
        )
        self.imap.add_message(
            build_raw_email(
                sender="seed-rd@example.com",
                to="bot@example.com",
                subject="R&D Baseline",
                body_text="Old R&D",
                message_id="<rd-seed@example.com>",
            ),
            folder=rd_wire,
        )

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # Watch INBOX, Archive/2026, and R&D
                res_set = await email_mod.tool_set_watch_folders({
                    "mode": "replace",
                    "folders": ["INBOX", "Archive/2026", "R&D"],
                })
                self.assertEqual(res_set["effectiveFolders"], ["INBOX", "Archive/2026", "R&D"])
                cfg = email_mod.load_active_config()
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg)  # baseline all 3

                # Add new email at UID 1 in Archive/2026 AND new email in R&D
                uid_arch = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Archive Thread",
                        body_text="Real Archive/2026 body",
                        message_id="<arch-thread-1@example.com>",
                    ),
                    folder="Archive/2026",
                )
                self.assertEqual(uid_arch, 1, "Archive/2026 UID 1 intentionally collides with INBOX UID 1")
                self.imap.add_message(
                    build_raw_email(
                        sender="rd@example.com",
                        to="bot@example.com",
                        subject="R&D Update",
                        body_text="Hello from R&D",
                        message_id="<rd-new-1@example.com>",
                    ),
                    folder=rd_wire,
                )
                await poller.sync_once_isolated(cfg)
                self.assertEqual(
                    {e["event_id"] for e in self.pushed_events},
                    {"<arch-thread-1@example.com>", "<rd-new-1@example.com>"},
                )

                # Blocker #1 (part 1): Bot replies to Archive/2026 thread -> folder MUST stay "Archive/2026",
                # and context/read MUST NOT select INBOX UID 1!
                await email_mod.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot1", "name": "OpsBot"},
                    "target": {"threadId": "email:arch-thread-1@example.com", "channelId": "alice@example.com"},
                    "payload": {"text": "Got it!"},
                })
                th_after_reply = email_mod.state_store.get_thread("email:arch-thread-1@example.com")
                assert th_after_reply is not None
                self.assertEqual(th_after_reply.get("folder"), "Archive/2026")
                ctx_after_reply = await email_mod.handle_context({"threadId": "email:arch-thread-1@example.com", "limit": 10})
                ctx_texts = "\n".join(m["text"] for m in ctx_after_reply["messages"])
                self.assertIn("Real Archive/2026 body", ctx_texts)
                self.assertNotIn("SECRET UNRELATED INBOX UID 1", ctx_texts)

                # Blocker #1 (part 2): Later reply on same thread arrives in INBOX (UID 2) -> cached UIDs MUST
                # reset to [2] (NOT [1, 2], which would leak unrelated INBOX UID 1!).
                uid_inbox_reply = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Re: Archive Thread",
                        body_text="Follow-up landed in INBOX",
                        message_id="<arch-thread-2@example.com>",
                        in_reply_to="<arch-thread-1@example.com>",
                        references="<arch-thread-1@example.com>",
                    ),
                    folder="INBOX",
                )
                await poller.sync_once_isolated(cfg)
                th_moved = email_mod.state_store.get_thread("email:arch-thread-1@example.com")
                assert th_moved is not None
                self.assertEqual(th_moved.get("folder"), "INBOX")
                self.assertEqual(th_moved.get("uids"), [uid_inbox_reply])
                ctx_moved = await email_mod.handle_context({"threadId": "email:arch-thread-1@example.com", "limit": 10})
                moved_texts = "\n".join(m["text"] for m in ctx_moved["messages"])
                self.assertIn("Follow-up landed in INBOX", moved_texts)
                self.assertNotIn("SECRET UNRELATED INBOX UID 1", moved_texts)

        asyncio.run(_run())

    def test_wave1_imap_regressions_idle_tls13_cursor_persist_empty_to_shutdown_and_manifest(self):
        # 1) CONN-I18N-01: English setup.modeLabel exists in manifest.json
        manifest = json.loads((EMAIL_DIR / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["setup"].get("modeLabel"), "Auto-Detect (Exchange / IMAP)")

        # 2) EMAIL-06: @conn.on_shutdown hook is registered and stops poller
        self.assertTrue(email_mod.conn._shutdown_handlers, "Expected @conn.on_shutdown handler registered")

        # 3) EMAIL-04: imap_idle_wait handles ssl.SSLWantReadError & BlockingIOError without disconnecting
        import ssl as _ssl

        class _FakeSock:
            def __init__(self) -> None:
                self._timeout: Optional[float] = 10.0

            def gettimeout(self) -> Optional[float]:
                return self._timeout

            def settimeout(self, t: Optional[float]) -> None:
                self._timeout = t

        class _FakeImap:
            def __init__(self) -> None:
                self.sock = _FakeSock()
                self.file = None
                self.tagged_commands: Dict[bytes, Any] = {}
                self.sent: List[bytes] = []
                self._steps = iter([
                    b"+ idling\r\n",
                    _ssl.SSLWantReadError("TLS 1.3 NewSessionTicket"),
                    BlockingIOError("would block"),
                    b"* 2 EXISTS\r\n",
                    b"T1 OK IDLE terminated\r\n",
                ])

            def _new_tag(self) -> bytes:
                return b"T1"

            def socket(self) -> Any:
                return self.sock

            def send(self, data: bytes) -> None:
                self.sent.append(data)

            def readline(self) -> bytes:
                nxt = next(self._steps)
                if isinstance(nxt, BaseException):
                    raise nxt
                return nxt

        fake_imap = _FakeImap()
        stop_ev = threading.Event()
        with patch.object(email_mod.select, "select", return_value=([fake_imap.sock], [], [])):
            saw = email_mod.imap_idle_wait(fake_imap, stop_ev, renew_sec=5.0)
        self.assertTrue(saw)
        self.assertIn(b"DONE\r\n", fake_imap.sent)

        # Also test non-blocking 1-byte probe on real unbuffered socketpair with split TCP frame
        s_client, s_server = socket.socketpair()
        try:
            class _RealPairImap:
                def __init__(self, sock: socket.socket) -> None:
                    self.sock = sock
                    self.file = sock.makefile("rb", buffering=0)
                    self.tagged_commands: Dict[bytes, Any] = {}

                def _new_tag(self) -> bytes:
                    return b"T2"

                def socket(self) -> socket.socket:
                    return self.sock

                def send(self, data: bytes) -> None:
                    self.sock.sendall(data)

                def readline(self) -> bytes:
                    return self.file.readline(65536)

            pair_imap = _RealPairImap(s_client)

            def _server_script() -> None:
                req = s_server.recv(64)
                assert b"IDLE" in req
                s_server.sendall(b"+ idling\r\n")
                time.sleep(0.05)
                s_server.sendall(b"* 5 ")
                time.sleep(0.03)
                s_server.sendall(b"EXISTS\r\n")
                done_req = s_server.recv(64)
                assert b"DONE" in done_req
                s_server.sendall(b"T2 OK IDLE terminated\r\n")

            srv_t = threading.Thread(target=_server_script, daemon=True)
            srv_t.start()
            try:
                self.assertTrue(email_mod.imap_idle_wait(pair_imap, threading.Event(), renew_sec=5.0))
            finally:
                srv_t.join(timeout=3.0)
                pair_imap.file.close()
        finally:
            s_client.close()
            s_server.close()

        async def _run():
            p1, p2, p3, p4 = self._patch_ycp()
            with p1, p2, p3, p4:
                # 4) EMAIL-06: handle_outbox treats empty list payload.meta.to == [] as unset
                await email_mod.handle_outbox({
                    "action": "send",
                    "bot": {"id": "bot1", "name": "OpsBot"},
                    "target": {"channelId": "alice@example.com"},
                    "payload": {"text": "Empty to list fallback", "meta": {"to": []}},
                })
                self.assertEqual(self.smtp.sent_messages[-1]["rcpt_tos"], ["alice@example.com"])

                await email_mod.handle_outbox({
                    "action": "reply",
                    "bot": {"id": "bot1", "name": "OpsBot"},
                    "target": {"channelId": "bob@example.com"},
                    "payload": {"text": "Reply empty to list fallback", "meta": {"to": []}},
                })
                self.assertEqual(self.smtp.sent_messages[-1]["rcpt_tos"], ["bob@example.com"])

                # 5) EMAIL-05 (IMAP): Mid-batch push_event failure still persists cursor progress for UID #1
                email_mod.state_store.reset_for_tests()
                self.kv_store.clear()
                self.pushed_events.clear()
                cfg = email_mod.load_active_config()
                poller = email_mod.ImapPoller(email_mod.conn, email_mod.state_store)
                await poller.sync_once_isolated(cfg)  # baseline

                uid1 = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Batch 1",
                        body_text="First",
                        message_id="<imap-partial-1@example.com>",
                    )
                )
                uid2 = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Batch 2",
                        body_text="Second",
                        message_id="<imap-partial-2@example.com>",
                    )
                )
                uid3 = self.imap.add_message(
                    build_raw_email(
                        sender="alice@example.com",
                        to="bot@example.com",
                        subject="Batch 3",
                        body_text="Third",
                        message_id="<imap-partial-3@example.com>",
                    )
                )

                calls = {"n": 0}

                async def flaky_push(**kwargs: Any) -> Dict[str, Any]:
                    calls["n"] += 1
                    if calls["n"] == 2:
                        raise RuntimeError("transient push failure on uid 2")
                    self.pushed_events.append(kwargs)
                    return {"results": [{"status": "accepted"}]}

                with patch.object(email_mod.conn, "push_event", new=AsyncMock(side_effect=flaky_push)):
                    with self.assertRaises(RuntimeError):
                        await poller.sync_once_isolated(cfg)

                self.assertEqual([e["event_id"] for e in self.pushed_events], ["<imap-partial-1@example.com>"])
                self.assertEqual(email_mod.state_store.last_uid, uid1)
                persisted = json.loads(self.kv_store[email_mod.KV_STATE_KEY])
                self.assertEqual(persisted["last_uid"], uid1)

                # Next sync resumes cleanly from uid2..uid3 with zero duplication of uid1
                await poller.sync_once_isolated(cfg)
                self.assertEqual(
                    [e["event_id"] for e in self.pushed_events],
                    ["<imap-partial-1@example.com>", "<imap-partial-2@example.com>", "<imap-partial-3@example.com>"],
                )
                self.assertEqual(email_mod.state_store.last_uid, uid3)
                self.assertGreater(uid2, uid1)

                # 6) Verify @conn.on_shutdown stops poller cleanly
                email_mod.poller._stop_event.clear()
                for cb in list(email_mod.conn._shutdown_handlers):
                    await cb()
                self.assertTrue(email_mod.poller._stop_event.is_set())

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
