#!/usr/bin/env python3
"""Zero-dependency Foxmail-style Email Auto-Discovery (Presets, MX Allowlist, Exchange Autodiscover, Autoconfig, Banner Probes).

Design invariants:
- Phase A is 100% unauthenticated (0 password attempts!) and bounded by a hard wall-clock deadline
  using daemon threads + Queue (never `with ThreadPoolExecutor()` which blocks on dead DNS).
- Phase B enforces a shared `AuthBudget(max_failed_attempts=2)` so wrong passwords can NEVER lock
  out corporate Active Directory accounts, and leverages unauthenticated NTLM Type 2 `MsvAvNbDomainName`
  to pick the right domain username format before sending credentials.
- SSRF hygiene: always blocks loopback, link-local/cloud metadata (169.254/16, fe80::/10), unspecified,
  and multicast IPs for discovered endpoints; allows RFC 1918 private IPs for TLS-verified corporate
  intranet hosts; never sends `Authorization` over plain HTTP or auto-followed redirects; rejects XXE.
"""

from __future__ import annotations

import contextlib
import imaplib
import ipaddress
import os
import queue
import re
import smtplib
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple
from xml.sax.saxutils import escape as xml_escape

from ntlm import (
    NtlmAuthError,
    NtlmChallenge,
    NtlmError,
    NtlmHttpClient,
    parse_www_authenticate,
)

MAX_DISCOVERY_XML_BYTES = 512 * 1024
_XXE_FORBIDDEN_RE = re.compile(rb"<!(?:DOCTYPE|ENTITY)\b", re.IGNORECASE)
_HOST_RE = re.compile(r"\A[A-Za-z0-9._:-]{1,255}\Z")

# ---------- Built-in Provider Presets & Trusted MX Allowlist ----------


@dataclass(frozen=True)
class ProviderPreset:
    name: str
    imap_host: str
    imap_port: int
    imap_security: str
    smtp_host: str
    smtp_port: int
    smtp_security: str
    needs_imap_id: bool = False
    auth_hint: str = ""
    oauth_only_hint: bool = False


_PRESET_QQ = ProviderPreset(
    name="QQ Mail",
    imap_host="imap.qq.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.qq.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="QQ Mail requires a 16-character authorization code generated in Mail Settings -> Account -> POP3/IMAP.",
)
_PRESET_EXMAIL_QQ = ProviderPreset(
    name="Tencent Exmail",
    imap_host="imap.exmail.qq.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.exmail.qq.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Tencent Exmail may require a client-specific password when WeChat/2FA binding is enabled.",
)
_PRESET_163 = ProviderPreset(
    name="163 Mail",
    imap_host="imap.163.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.163.com",
    smtp_port=465,
    smtp_security="ssl",
    needs_imap_id=True,
    auth_hint="163 Mail requires an IMAP/SMTP authorization password (not your web login password).",
)
_PRESET_126 = ProviderPreset(
    name="126 Mail",
    imap_host="imap.126.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.126.com",
    smtp_port=465,
    smtp_security="ssl",
    needs_imap_id=True,
    auth_hint="126 Mail requires an IMAP/SMTP authorization password (not your web login password).",
)
_PRESET_YEAH = ProviderPreset(
    name="Yeah.net Mail",
    imap_host="imap.yeah.net",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.yeah.net",
    smtp_port=465,
    smtp_security="ssl",
    needs_imap_id=True,
    auth_hint="Yeah.net requires an IMAP/SMTP authorization password (not your web login password).",
)
_PRESET_QIYE_163 = ProviderPreset(
    name="NetEase Enterprise Mail",
    imap_host="imap.qiye.163.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.qiye.163.com",
    smtp_port=465,
    smtp_security="ssl",
    needs_imap_id=True,
    auth_hint="NetEase Enterprise Mail may require a client authorization password.",
)
_PRESET_GMAIL = ProviderPreset(
    name="Gmail",
    imap_host="imap.gmail.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.gmail.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Gmail requires a 16-character Google App Password (enable 2-Step Verification -> App Passwords).",
)
_PRESET_ICLOUD = ProviderPreset(
    name="iCloud Mail",
    imap_host="imap.mail.me.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.mail.me.com",
    smtp_port=587,
    smtp_security="starttls",
    auth_hint="iCloud Mail requires an Apple App-Specific Password generated at appleid.apple.com.",
)
_PRESET_OUTLOOK = ProviderPreset(
    name="Outlook / Microsoft 365",
    imap_host="outlook.office365.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.office365.com",
    smtp_port=587,
    smtp_security="starttls",
    oauth_only_hint=True,
    auth_hint=(
        "Microsoft retired Basic Auth / password login for Outlook.com and Microsoft 365 IMAP/SMTP; "
        "OAuth2 is required for Microsoft cloud mailboxes."
    ),
)
_PRESET_ALIYUN = ProviderPreset(
    name="Aliyun Mail",
    imap_host="imap.aliyun.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.aliyun.com",
    smtp_port=465,
    smtp_security="ssl",
)
_PRESET_ALIMAIL_ENT = ProviderPreset(
    name="Alibaba Enterprise Mail",
    imap_host="imap.qiye.aliyun.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.qiye.aliyun.com",
    smtp_port=465,
    smtp_security="ssl",
)
_PRESET_FEISHU_MAIL = ProviderPreset(
    name="Feishu Mail",
    imap_host="imap.feishu.cn",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.feishu.cn",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Feishu Mail requires a dedicated third-party client password from Mail Settings.",
)
_PRESET_LARK_MAIL = ProviderPreset(
    name="Lark Mail",
    imap_host="imap.larksuite.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.larksuite.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Lark Mail requires a dedicated third-party client password from Mail Settings.",
)
_PRESET_FASTMAIL = ProviderPreset(
    name="Fastmail",
    imap_host="imap.fastmail.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.fastmail.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Fastmail requires an App Password with IMAP/SMTP access.",
)
_PRESET_ZOHO = ProviderPreset(
    name="Zoho Mail",
    imap_host="imap.zoho.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.zoho.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Zoho Mail requires an Application-Specific Password if TFA is enabled.",
)
_PRESET_YAHOO = ProviderPreset(
    name="Yahoo Mail",
    imap_host="imap.mail.yahoo.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.mail.yahoo.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Yahoo Mail requires an App Password generated in Account Security settings.",
)
_PRESET_SINA = ProviderPreset(
    name="Sina Mail",
    imap_host="imap.sina.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.sina.com",
    smtp_port=465,
    smtp_security="ssl",
    auth_hint="Sina Mail requires an authorization code enabled in POP3/IMAP settings.",
)
_PRESET_SOHU = ProviderPreset(
    name="Sohu Mail",
    imap_host="imap.sohu.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.sohu.com",
    smtp_port=465,
    smtp_security="ssl",
)
_PRESET_139 = ProviderPreset(
    name="139 Mail",
    imap_host="imap.139.com",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.139.com",
    smtp_port=465,
    smtp_security="ssl",
)
_PRESET_189 = ProviderPreset(
    name="189 Mail",
    imap_host="imap.189.cn",
    imap_port=993,
    imap_security="ssl",
    smtp_host="smtp.189.cn",
    smtp_port=465,
    smtp_security="ssl",
)

PROVIDER_PRESETS: Dict[str, ProviderPreset] = {
    "qq.com": _PRESET_QQ,
    "foxmail.com": _PRESET_QQ,
    "vip.qq.com": _PRESET_QQ,
    "163.com": _PRESET_163,
    "126.com": _PRESET_126,
    "yeah.net": _PRESET_YEAH,
    "gmail.com": _PRESET_GMAIL,
    "googlemail.com": _PRESET_GMAIL,
    "icloud.com": _PRESET_ICLOUD,
    "me.com": _PRESET_ICLOUD,
    "mac.com": _PRESET_ICLOUD,
    "outlook.com": _PRESET_OUTLOOK,
    "hotmail.com": _PRESET_OUTLOOK,
    "live.com": _PRESET_OUTLOOK,
    "msn.com": _PRESET_OUTLOOK,
    "aliyun.com": _PRESET_ALIYUN,
    "sina.com": _PRESET_SINA,
    "sina.cn": _PRESET_SINA,
    "sohu.com": _PRESET_SOHU,
    "139.com": _PRESET_139,
    "189.cn": _PRESET_189,
    "fastmail.com": _PRESET_FASTMAIL,
    "fastmail.fm": _PRESET_FASTMAIL,
    "zoho.com": _PRESET_ZOHO,
    "yahoo.com": _PRESET_YAHOO,
}

# Hardcoded allowlist mapping MX host suffixes to verified cloud provider endpoints (zero SSRF risk).
MX_PROVIDER_ALLOWLIST: Tuple[Tuple[str, ProviderPreset], ...] = (
    ("exmail.qq.com", _PRESET_EXMAIL_QQ),
    ("mxbiz1.qq.com", _PRESET_EXMAIL_QQ),
    ("mxbiz2.qq.com", _PRESET_EXMAIL_QQ),
    ("mxhichina.com", _PRESET_ALIMAIL_ENT),
    ("qiye.aliyun.com", _PRESET_ALIMAIL_ENT),
    ("qiye.163.com", _PRESET_QIYE_163),
    ("ym.163.com", _PRESET_QIYE_163),
    ("feishu.cn", _PRESET_FEISHU_MAIL),
    ("larksuite.com", _PRESET_LARK_MAIL),
    ("google.com", _PRESET_GMAIL),
    ("googlemail.com", _PRESET_GMAIL),
    ("messagingengine.com", _PRESET_FASTMAIL),
    ("zoho.com", _PRESET_ZOHO),
    ("zoho.eu", _PRESET_ZOHO),
    ("mail.protection.outlook.com", _PRESET_OUTLOOK),
)

NETEASE_IMAP_HOST_SUFFIXES = ("163.com", "126.com", "yeah.net")


def needs_netease_imap_id(imap_host: str) -> bool:
    h = str(imap_host or "").strip().lower().rstrip(".")
    return any(h == suf or h.endswith("." + suf) for suf in NETEASE_IMAP_HOST_SUFFIXES)


def lookup_provider_preset(email_address: str) -> Optional[ProviderPreset]:
    if "@" not in email_address:
        return None
    domain = email_address.rsplit("@", 1)[1].strip().lower().rstrip(".")
    return PROVIDER_PRESETS.get(domain)


def match_mx_allowlist(mx_hosts: Sequence[str]) -> Optional[ProviderPreset]:
    for raw in mx_hosts:
        h = str(raw or "").strip().lower().rstrip(".")
        if not h:
            continue
        for suffix, preset in MX_PROVIDER_ALLOWLIST:
            if h == suffix or h.endswith("." + suffix):
                return preset
    return None


def provider_auth_hint_for(email_address: str, *, host: str = "", protocol: str = "") -> str:
    preset = lookup_provider_preset(email_address)
    if preset and preset.auth_hint:
        return preset.auth_hint
    h = str(host or "").strip().lower()
    if "outlook.office365.com" in h or "office365.com" in h:
        return _PRESET_OUTLOOK.auth_hint
    if "gmail.com" in h:
        return _PRESET_GMAIL.auth_hint
    if "qq.com" in h:
        return _PRESET_QQ.auth_hint
    if needs_netease_imap_id(h):
        return _PRESET_163.auth_hint
    if "mail.me.com" in h:
        return _PRESET_ICLOUD.auth_hint
    if protocol == "ews":
        return "Verify your password or set Advanced -> Login Username (for example DOMAIN\\user)."
    return ""


# ---------- SSRF & URL Validation for Auto-Discovered Endpoints ----------

_CGNAT_NETWORK = ipaddress.ip_network("100.64.0.0/10")

# Explicit hosted Microsoft Exchange / Office 365 domains permitted for cross-domain EwsUrl.
_TRUSTED_HOSTED_EWS_DOMAINS: Tuple[str, ...] = (
    "outlook.office365.com",
    "outlook.office.com",
    "outlook.live.com",
    "partner.outlook.cn",
    "outlook.com",
    "office365.com",
    "outlook.cn",
    "partner.outlook.com",
    "office365.us",
    "outlook.office365.us",
)


def is_blocked_discovered_ip(ip_str: str) -> bool:
    """Block loopback, link-local/metadata, unspecified, multicast, CGNAT, 6to4, and Teredo; allow RFC 1918 intranet IPs."""
    raw = str(ip_str or "").strip().lower()
    if raw.startswith("[") and raw.endswith("]"):
        raw = raw[1:-1]
    if "%" in raw:
        raw = raw.split("%", 1)[0]
    try:
        ip = ipaddress.ip_address(raw)
    except ValueError:
        return False
    if isinstance(ip, ipaddress.IPv6Address):
        if ip.ipv4_mapped is not None:
            ip = ip.ipv4_mapped
        elif ip.sixtofour is not None or ip.teredo is not None:
            return True
    if isinstance(ip, ipaddress.IPv4Address) and ip in _CGNAT_NETWORK:
        return True
    return bool(ip.is_loopback or ip.is_link_local or ip.is_unspecified or ip.is_multicast)


def is_blocked_discovered_host(host: str) -> bool:
    h = str(host or "").strip().lower().rstrip(".")
    if not h or h == "localhost" or h.endswith(".localhost"):
        return True
    if is_blocked_discovered_ip(h):
        return True
    return False


def _host_resolves_to_blocked_ip(host: str) -> bool:
    if is_blocked_discovered_host(host):
        return True
    try:
        infos = socket.getaddrinfo(host, None, proto=socket.IPPROTO_TCP)
    except OSError:
        return False
    for info in infos:
        addr = info[4][0]
        if is_blocked_discovered_ip(addr):
            return True
    return False


def is_same_or_subdomain(host: str, domain: str) -> bool:
    h = str(host or "").strip().lower().rstrip(".")
    d = str(domain or "").strip().lower().rstrip(".")
    return bool(h and d and (h == d or h.endswith("." + d)))


def validate_discovered_https_url(
    url: str,
    *,
    require_same_domain: Optional[str] = None,
    allowed_domains: Optional[Sequence[str]] = None,
    check_dns: bool = True,
) -> str:
    """Validate an auto-discovered HTTPS endpoint (no credentials, no query/fragment, no blocked IPs)."""
    raw = str(url or "").strip()
    if not raw or any(ord(c) < 0x20 or ord(c) == 0x7F or c.isspace() for c in raw):
        raise ValueError("Invalid discovered URL")
    parsed = urllib.parse.urlparse(raw)
    if parsed.scheme.lower() != "https":
        raise ValueError(f"Discovered endpoint must use https://: {raw!r}")
    if parsed.username is not None or parsed.password is not None or "@" in parsed.netloc:
        raise ValueError("Discovered URL must not contain credentials")
    if parsed.params or parsed.query or parsed.fragment:
        raise ValueError("Discovered URL must not contain query or fragment")
    host = (parsed.hostname or "").lower()
    if not host or is_blocked_discovered_host(host):
        raise ValueError(f"Blocked discovered host: {host!r}")
    if require_same_domain:
        permitted = is_same_or_subdomain(host, require_same_domain)
        if not permitted and allowed_domains:
            permitted = any(is_same_or_subdomain(host, dom) for dom in allowed_domains)
        if not permitted:
            raise ValueError(f"Discovered host {host!r} is outside domain {require_same_domain!r}")
    if check_dns and _host_resolves_to_blocked_ip(host):
        raise ValueError(f"Discovered host {host!r} resolves to a blocked IP address")
    port = parsed.port
    host_fmt = f"[{host}]" if ":" in host else host
    path = parsed.path or "/"
    return f"https://{host_fmt}" + (f":{port}" if port is not None else "") + path


# ---------- Pure-Stdlib 1.5s Capped MX Lookup ----------


def _read_unix_nameservers() -> List[str]:
    servers: List[str] = []
    try:
        with open("/etc/resolv.conf", "r", encoding="utf-8", errors="ignore") as f:
            for line in f:
                parts = line.strip().split()
                if len(parts) >= 2 and parts[0] == "nameserver":
                    ns = parts[1].strip()
                    try:
                        ip = ipaddress.ip_address(ns)
                        if isinstance(ip, ipaddress.IPv4Address):
                            servers.append(ns)
                    except ValueError:
                        continue
    except OSError:
        pass
    return servers[:2]


def _decode_dns_name(packet: bytes, offset: int) -> Tuple[str, int]:
    labels: List[str] = []
    jumped = False
    orig_next = offset
    seen_offsets = set()
    while offset < len(packet):
        if offset in seen_offsets:
            break
        seen_offsets.add(offset)
        length = packet[offset]
        if length == 0:
            if not jumped:
                orig_next = offset + 1
            break
        if (length & 0xC0) == 0xC0:
            if offset + 1 >= len(packet):
                break
            ptr = ((length & 0x3F) << 8) | packet[offset + 1]
            if not jumped:
                orig_next = offset + 2
                jumped = True
            offset = ptr
            continue
        offset += 1
        if offset + length > len(packet):
            break
        labels.append(packet[offset : offset + length].decode("ascii", errors="ignore"))
        offset += length
    return ".".join(labels), orig_next


def _query_mx_udp(domain: str, nameserver: str, timeout: float) -> List[str]:
    txid = int.from_bytes(os.urandom(2), "big")
    header = struct.pack(">HHHHHH", txid, 0x0100, 1, 0, 0, 0)
    qname = b"".join(bytes([len(p)]) + p.encode("ascii") for p in domain.strip(".").split(".") if p) + b"\x00"
    packet = header + qname + struct.pack(">HH", 15, 1)  # TYPE=MX(15), CLASS=IN(1)

    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(timeout)
    try:
        sock.sendto(packet, (nameserver, 53))
        resp, _ = sock.recvfrom(4096)
    finally:
        sock.close()

    if len(resp) < 12 or struct.unpack_from(">H", resp, 0)[0] != txid:
        return []
    qdcount, ancount = struct.unpack_from(">HH", resp, 4)
    pos = 12
    for _ in range(qdcount):
        _, pos = _decode_dns_name(resp, pos)
        pos += 4
    mx_entries: List[Tuple[int, str]] = []
    for _ in range(ancount):
        if pos >= len(resp):
            break
        _, pos = _decode_dns_name(resp, pos)
        if pos + 10 > len(resp):
            break
        rtype, _rclass, _ttl, rdlen = struct.unpack_from(">HHIH", resp, pos)
        pos += 10
        if pos + rdlen > len(resp):
            break
        if rtype == 15 and rdlen >= 3:
            pref = struct.unpack_from(">H", resp, pos)[0]
            exch, _ = _decode_dns_name(resp, pos + 2)
            if exch:
                mx_entries.append((pref, exch.lower()))
        pos += rdlen
    mx_entries.sort(key=lambda item: item[0])
    return [host for _, host in mx_entries]


def _query_mx_windows(domain: str, timeout: float) -> List[str]:
    if not _HOST_RE.fullmatch(domain) or domain.startswith("-"):
        return []
    creationflags = 0x08000000 if sys.platform == "win32" else 0
    try:
        proc = subprocess.run(
            ["nslookup", "-type=mx", domain],
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
            creationflags=creationflags,
        )
    except Exception:
        return []
    mx: List[Tuple[int, str]] = []
    for line in (proc.stdout or "").splitlines():
        m = re.search(r"MX\s+preference\s*=\s*(\d+),\s*mail\s+exchanger\s*=\s*([A-Za-z0-9._-]+)", line, re.IGNORECASE)
        if m:
            mx.append((int(m.group(1)), m.group(2).rstrip(".").lower()))
    mx.sort(key=lambda item: item[0])
    return [h for _, h in mx]


def lookup_mx_hosts(domain: str, *, timeout: float = 1.5) -> List[str]:
    """Best-effort stdlib MX lookup capped at `timeout` seconds; returns [] on any failure."""
    clean = str(domain or "").strip().lower().rstrip(".")
    if not clean or "." not in clean or not _HOST_RE.fullmatch(clean):
        return []
    if sys.platform == "win32":
        return _query_mx_windows(clean, timeout)
    for ns in _read_unix_nameservers():
        try:
            res = _query_mx_udp(clean, ns, timeout)
            if res:
                return res
        except Exception:
            continue
    return []


# ---------- Safe Autodiscover & Mozilla Autoconfig XML Parsers ----------


def _safe_parse_xml(raw: bytes) -> ET.Element:
    if len(raw) > MAX_DISCOVERY_XML_BYTES:
        raise ValueError("Discovery XML exceeded 512 KiB limit")
    if _XXE_FORBIDDEN_RE.search(raw):
        raise ValueError("Rejected XML containing DOCTYPE or ENTITY")
    return ET.fromstring(raw)


def _strip_ns(tag: str) -> str:
    return tag.rsplit("}", 1)[-1] if "}" in tag else tag


def parse_autodiscover_xml(raw: bytes, *, email_domain: str = "", check_dns: bool = True) -> Dict[str, str]:
    """Parse Exchange POX Autodiscover XML safely; prefers EXPR EwsUrl over EXCH EwsUrl."""
    root = _safe_parse_xml(raw)
    expr_ews = ""
    exch_ews = ""
    redirect_url = ""
    redirect_addr = ""

    for elem in root.iter():
        name = _strip_ns(elem.tag)
        if name == "RedirectUrl" and elem.text and not redirect_url:
            redirect_url = elem.text.strip()
        elif name == "RedirectAddr" and elem.text and not redirect_addr:
            redirect_addr = elem.text.strip()
        elif name == "Protocol":
            ptype = ""
            ews_url = ""
            for child in elem:
                cname = _strip_ns(child.tag)
                if cname == "Type" and child.text:
                    ptype = child.text.strip().upper()
                elif cname == "EwsUrl" and child.text:
                    ews_url = child.text.strip()
            if ews_url:
                if ptype == "EXPR" and not expr_ews:
                    expr_ews = ews_url
                elif ptype == "EXCH" and not exch_ews:
                    exch_ews = ews_url
                elif not exch_ews:
                    exch_ews = ews_url

    chosen = expr_ews or exch_ews
    out: Dict[str, str] = {}
    domain_bound = str(email_domain or "").strip().lower().rstrip(".") or None
    if chosen:
        out["ewsUrl"] = validate_discovered_https_url(
            chosen,
            require_same_domain=domain_bound,
            allowed_domains=_TRUSTED_HOSTED_EWS_DOMAINS if domain_bound else None,
            check_dns=check_dns,
        )
    if redirect_url:
        out["redirectUrl"] = validate_discovered_https_url(
            redirect_url,
            require_same_domain=domain_bound,
            allowed_domains=_TRUSTED_HOSTED_EWS_DOMAINS if domain_bound else None,
            check_dns=check_dns,
        )
    if redirect_addr and "@" in redirect_addr:
        out["redirectAddr"] = redirect_addr
    return out


def parse_autoconfig_xml(raw: bytes, *, check_dns: bool = True) -> Dict[str, Any]:
    """Parse Mozilla ISPDB / well-known `config-v1.1.xml` safely."""
    root = _safe_parse_xml(raw)
    imap_cfg: Optional[Dict[str, Any]] = None
    smtp_cfg: Optional[Dict[str, Any]] = None

    def _map_sec(val: str) -> str:
        low = val.strip().lower()
        if low in ("ssl", "tls"):
            return "ssl"
        if low == "starttls":
            return "starttls"
        return "none"

    for elem in root.iter():
        tag = _strip_ns(elem.tag)
        if tag not in ("incomingServer", "outgoingServer"):
            continue
        stype = (elem.attrib.get("type") or "").strip().lower()
        host = ""
        port = 0
        sec = "ssl"
        for child in elem:
            ctag = _strip_ns(child.tag)
            ctext = (child.text or "").strip()
            if ctag == "hostname":
                host = ctext
            elif ctag == "port":
                with contextlib.suppress(ValueError):
                    port = int(ctext)
            elif ctag == "socketType":
                sec = _map_sec(ctext)
        if not host or not _HOST_RE.fullmatch(host) or is_blocked_discovered_host(host):
            continue
        if check_dns and _host_resolves_to_blocked_ip(host):
            continue
        if sec == "none":
            continue  # Refuse unencrypted auto-discovered mail settings.
        if tag == "incomingServer" and stype == "imap" and imap_cfg is None:
            imap_cfg = {"host": host, "port": port or (993 if sec == "ssl" else 143), "security": sec}
        elif tag == "outgoingServer" and stype == "smtp" and smtp_cfg is None:
            smtp_cfg = {"host": host, "port": port or (465 if sec == "ssl" else 587), "security": sec}

    out: Dict[str, Any] = {}
    if imap_cfg:
        out["imap"] = imap_cfg
    if smtp_cfg:
        out["smtp"] = smtp_cfg
    return out


# ---------- Auth Budget & Smart Candidate Username Builder ----------


class AuthBudget:
    """Shared anti-lockout budget capping total failed auth attempts across discovery & checks."""

    def __init__(self, max_failed_attempts: int = 2) -> None:
        self.max_failed_attempts = max(1, int(max_failed_attempts))
        self.failed_attempts = 0

    @property
    def exhausted(self) -> bool:
        return self.failed_attempts >= self.max_failed_attempts

    def record_failure(self) -> None:
        self.failed_attempts += 1


def build_candidate_usernames(
    email_address: str,
    *,
    explicit_username: str = "",
    nb_domain: str = "",
    dns_domain: str = "",
    is_preset: bool = False,
    protocol: str = "auto",
    os_userdomain: Optional[str] = None,
    os_username: Optional[str] = None,
) -> List[str]:
    """Build a minimal (1-2 item) prioritized list of candidate usernames to prevent AD lockout."""
    if explicit_username and explicit_username.strip():
        return [explicit_username.strip()]
    if is_preset:
        return [email_address]

    local, email_domain = email_address.rsplit("@", 1) if "@" in email_address else (email_address, "")
    email_domain = email_domain.strip().lower()

    if protocol == "ews":
        env_dom = (os_userdomain if os_userdomain is not None else os.environ.get("USERDOMAIN", "")).strip()
        env_user = (os_username if os_username is not None else os.environ.get("USERNAME", "")).strip()
        nb = nb_domain.strip()
        dns = dns_domain.strip().lower()

        if nb and env_dom and env_user and env_dom.lower() == nb.lower() and env_user.lower() == local.lower():
            return [f"{nb}\\{local}", email_address]
        if nb and dns and dns != email_domain:
            return [email_address, f"{nb}\\{local}"]
        if nb:
            return [email_address, f"{nb}\\{local}"]
        if dns:
            return [email_address, f"{dns}\\{local}"]
        if env_dom and env_user and env_user.lower() == local.lower():
            return [f"{env_dom}\\{local}", email_address]
        if email_domain:
            return [email_address, f"{email_domain}\\{local}"]
        return [email_address]

    # Non-preset corporate IMAP: try email address first, then NetBIOS/domain prefix if available.
    if nb_domain.strip():
        return [email_address, f"{nb_domain.strip()}\\{local}"]
    return [email_address]


# ---------- Phase A: Unauthenticated Parallel Probing (Daemon Threads, Hard Deadline) ----------


@dataclass
class EwsCandidate:
    ews_url: str
    schemes: List[str] = field(default_factory=list)
    challenge: Optional[NtlmChallenge] = None
    source: str = "direct"


@dataclass
class AutodiscoverCandidate:
    url: str
    schemes: List[str] = field(default_factory=list)
    challenge: Optional[NtlmChallenge] = None


@dataclass
class ImapCandidate:
    host: str
    port: int
    security: str
    capabilities: Tuple[str, ...] = ()


@dataclass
class SmtpCandidate:
    host: str
    port: int
    security: str


@dataclass
class PhaseAResult:
    preset: Optional[ProviderPreset] = None
    mx_preset: Optional[ProviderPreset] = None
    autoconfig: Dict[str, Any] = field(default_factory=dict)
    ews_candidates: List[EwsCandidate] = field(default_factory=list)
    autodiscover_candidates: List[AutodiscoverCandidate] = field(default_factory=list)
    imap_candidates: List[ImapCandidate] = field(default_factory=list)
    smtp_candidates: List[SmtpCandidate] = field(default_factory=list)


def _probe_imap_banner(host: str, port: int, security: str, ssl_ctx: ssl.SSLContext, timeout: float) -> Optional[ImapCandidate]:
    if _host_resolves_to_blocked_ip(host):
        return None
    imap: Optional[imaplib.IMAP4] = None
    try:
        if security == "ssl":
            imap = imaplib.IMAP4_SSL(host, port, ssl_context=ssl_ctx, timeout=timeout)
        else:
            imap = imaplib.IMAP4(host, port, timeout=timeout)
            if security == "starttls":
                imap.starttls(ssl_context=ssl_ctx)
        caps = tuple(str(c).upper() for c in (getattr(imap, "capabilities", ()) or ()))
        if "LOGINDISABLED" in caps and "AUTH=PLAIN" not in caps:
            return None
        return ImapCandidate(host=host, port=port, security=security, capabilities=caps)
    except Exception:
        return None
    finally:
        if imap is not None:
            with contextlib.suppress(Exception):
                imap.shutdown()


def _probe_smtp_banner(host: str, port: int, security: str, ssl_ctx: ssl.SSLContext, timeout: float) -> Optional[SmtpCandidate]:
    if _host_resolves_to_blocked_ip(host):
        return None
    smtp: Optional[smtplib.SMTP] = None
    try:
        if security == "ssl":
            smtp = smtplib.SMTP_SSL(timeout=timeout, context=ssl_ctx)
        else:
            smtp = smtplib.SMTP(timeout=timeout)
        smtp._host = host
        code, _ = smtp.connect(host, port)
        if code != 220:
            return None
        smtp.ehlo()
        if security == "starttls":
            if not smtp.has_extn("starttls"):
                return None
            smtp.starttls(context=ssl_ctx)
            smtp.ehlo()
        if not smtp.has_extn("auth"):
            return None
        return SmtpCandidate(host=host, port=port, security=security)
    except Exception:
        return None
    finally:
        if smtp is not None:
            with contextlib.suppress(Exception):
                smtp.close()


def _probe_ews_unauth(url: str, ssl_ctx: ssl.SSLContext, timeout: float) -> Optional[EwsCandidate]:
    parsed = urllib.parse.urlparse(url)
    if not parsed.hostname or _host_resolves_to_blocked_ip(parsed.hostname):
        return None
    client = NtlmHttpClient(url, ssl_context=ssl_ctx)
    try:
        res = client.probe_unauthenticated(timeout=timeout, fetch_ntlm_challenge=True)
        if res["status"] == 401 and any(s in ("ntlm", "basic", "negotiate") for s in res["schemes"]):
            return EwsCandidate(
                ews_url=url,
                schemes=res["schemes"],
                challenge=res.get("challenge"),
                source="direct",
            )
    except Exception:
        return None
    finally:
        client.close()
    return None


def _probe_autodiscover_unauth(
    url: str,
    email_domain: str,
    ssl_ctx: ssl.SSLContext,
    timeout: float,
) -> Optional[AutodiscoverCandidate]:
    parsed = urllib.parse.urlparse(url)
    if not parsed.hostname or _host_resolves_to_blocked_ip(parsed.hostname):
        return None
    client = NtlmHttpClient(url, ssl_context=ssl_ctx)
    try:
        res = client.probe_unauthenticated(timeout=timeout, fetch_ntlm_challenge=(parsed.scheme == "https"))
        if parsed.scheme == "http":
            # Only follow plain-HTTP autodiscover 301/302 if target is HTTPS on same domain.
            if res["status"] in (301, 302, 307, 308) and res["location"]:
                try:
                    target = validate_discovered_https_url(res["location"], require_same_domain=email_domain)
                except ValueError:
                    return None
                return _probe_autodiscover_unauth(target, email_domain, ssl_ctx, max(0.5, timeout * 0.6))
            return None
        if res["status"] == 401 and any(s in ("ntlm", "basic", "negotiate") for s in res["schemes"]):
            return AutodiscoverCandidate(
                url=url,
                schemes=res["schemes"],
                challenge=res.get("challenge"),
            )
    except Exception:
        return None
    finally:
        client.close()
    return None


def _probe_autoconfig_xml(url: str, ssl_ctx: ssl.SSLContext, timeout: float) -> Optional[Dict[str, Any]]:
    parsed = urllib.parse.urlparse(url)
    if not parsed.hostname or _host_resolves_to_blocked_ip(parsed.hostname):
        return None
    client = NtlmHttpClient(url, ssl_context=ssl_ctx)
    try:
        conn = client._open_connection(timeout)
        conn.request("GET", client.default_path, headers={"User-Agent": client.user_agent})
        resp = conn.getresponse()
        if resp.status != 200:
            return None
        raw = resp.read(MAX_DISCOVERY_XML_BYTES + 1)
        if len(raw) > MAX_DISCOVERY_XML_BYTES:
            return None
        parsed_cfg = parse_autoconfig_xml(raw, check_dns=True)
        return parsed_cfg if parsed_cfg else None
    except Exception:
        return None
    finally:
        client.close()


def phase_a_discover_unauthenticated(
    email_address: str,
    *,
    protocol: str = "auto",
    ssl_context: Optional[ssl.SSLContext] = None,
    timeout_sec: float = 3.0,
) -> PhaseAResult:
    """Run unauthenticated discovery using daemon threads bounded by a strict wall-clock deadline."""
    result = PhaseAResult()
    if "@" not in email_address:
        return result
    domain = email_address.rsplit("@", 1)[1].strip().lower().rstrip(".")
    proto = (protocol or "auto").strip().lower()

    # 1. Instant preset match (0ms, no probing required unless user explicitly forced EWS).
    preset = lookup_provider_preset(email_address)
    if preset is not None and proto != "ews":
        result.preset = preset
        return result

    ctx = ssl_context or ssl.create_default_context()
    deadline = time.monotonic() + max(0.5, float(timeout_sec))
    q: "queue.Queue[Tuple[str, Any]]" = queue.Queue()
    tasks: List[Tuple[str, Callable[[], Any]]] = []

    if proto != "ews":
        tasks.append(("mx", lambda: match_mx_allowlist(lookup_mx_hosts(domain, timeout=min(1.5, timeout_sec)))))

    if proto in ("auto", "ews"):
        for sub in ("webmail", "mail", "owa", "exchange"):
            u = f"https://{sub}.{domain}/EWS/Exchange.asmx"
            tasks.append(("ews", lambda url=u: _probe_ews_unauth(url, ctx, min(2.5, timeout_sec))))
        for u in (
            f"https://autodiscover.{domain}/autodiscover/autodiscover.xml",
            f"https://webmail.{domain}/autodiscover/autodiscover.xml",
            f"http://autodiscover.{domain}/autodiscover/autodiscover.xml",
        ):
            tasks.append(("autodiscover", lambda url=u: _probe_autodiscover_unauth(url, domain, ctx, min(2.5, timeout_sec))))

    if proto in ("auto", "imap"):
        for u in (
            f"https://autoconfig.{domain}/mail/config-v1.1.xml",
            f"https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml",
        ):
            tasks.append(("autoconfig", lambda url=u: _probe_autoconfig_xml(url, ctx, min(2.0, timeout_sec))))
        for h in (f"imap.{domain}", f"mail.{domain}", f"webmail.{domain}"):
            tasks.append(("imap", lambda host=h: _probe_imap_banner(host, 993, "ssl", ctx, min(2.2, timeout_sec))))
        for h in (f"smtp.{domain}", f"mail.{domain}", f"webmail.{domain}"):
            tasks.append(("smtp", lambda host=h: _probe_smtp_banner(host, 587, "starttls", ctx, min(2.2, timeout_sec))))
            tasks.append(("smtp", lambda host=h: _probe_smtp_banner(host, 465, "ssl", ctx, min(2.2, timeout_sec))))

    def _runner(kind: str, fn: Callable[[], Any]) -> None:
        try:
            val = fn()
        except Exception:
            val = None
        q.put((kind, val))

    for kind, fn in tasks:
        threading.Thread(target=_runner, args=(kind, fn), daemon=True).start()

    remaining_tasks = len(tasks)
    while remaining_tasks > 0:
        wait = deadline - time.monotonic()
        if wait <= 0:
            break
        try:
            kind, val = q.get(timeout=wait)
        except queue.Empty:
            break
        remaining_tasks -= 1
        if val is None:
            continue
        if kind == "mx" and result.mx_preset is None:
            result.mx_preset = val
        elif kind == "autoconfig" and not result.autoconfig:
            result.autoconfig = val
        elif kind == "ews":
            if not any(c.ews_url == val.ews_url for c in result.ews_candidates):
                result.ews_candidates.append(val)
        elif kind == "autodiscover":
            if not any(c.url == val.url for c in result.autodiscover_candidates):
                result.autodiscover_candidates.append(val)
        elif kind == "imap":
            if not any((c.host, c.port, c.security) == (val.host, val.port, val.security) for c in result.imap_candidates):
                result.imap_candidates.append(val)
        elif kind == "smtp":
            if not any((c.host, c.port, c.security) == (val.host, val.port, val.security) for c in result.smtp_candidates):
                result.smtp_candidates.append(val)

    # Prefer well-ordered hosts (webmail/mail for EWS, imap/mail/webmail for IMAP, smtp/mail/webmail for SMTP).
    def _ews_rank(c: EwsCandidate) -> Tuple[int, str]:
        h = urllib.parse.urlparse(c.ews_url).hostname or ""
        for idx, pref in enumerate(("webmail.", "mail.", "owa.", "exchange.")):
            if h.startswith(pref):
                return (idx, h)
        return (9, h)

    def _host_rank(host: str, prefs: Sequence[str]) -> Tuple[int, str]:
        for idx, pref in enumerate(prefs):
            if host.startswith(pref):
                return (idx, host)
        return (9, host)

    result.ews_candidates.sort(key=_ews_rank)
    result.imap_candidates.sort(key=lambda c: (_host_rank(c.host, ("imap.", "mail.", "webmail.")), 0 if c.security == "ssl" else 1))
    result.smtp_candidates.sort(key=lambda c: (_host_rank(c.host, ("smtp.", "mail.", "webmail.")), 0 if c.security == "starttls" else 1))
    return result


def fetch_autodiscover_ews_url(
    autodiscover_url: str,
    *,
    email_address: str,
    username: str,
    password: str,
    auth_mode: str = "auto",
    ssl_context: Optional[ssl.SSLContext] = None,
    timeout: float = 5.0,
    _depth: int = 0,
) -> Optional[str]:
    """Perform an authenticated Exchange POX Autodiscover POST and return the validated EWS URL."""
    if _depth >= 3:
        return None
    email_domain = email_address.rsplit("@", 1)[1].strip().lower() if "@" in email_address else ""
    domain_bound = email_domain.rstrip(".") or None
    hosted_allowlist = _TRUSTED_HOSTED_EWS_DOMAINS if domain_bound else None
    autodiscover_url = validate_discovered_https_url(
        autodiscover_url,
        require_same_domain=domain_bound,
        allowed_domains=hosted_allowlist,
        check_dns=True,
    )
    req_xml = (
        '<?xml version="1.0" encoding="utf-8"?>'
        '<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006">'
        "<Request>"
        f"<EMailAddress>{xml_escape(email_address)}</EMailAddress>"
        "<AcceptableResponseSchema>"
        "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a"
        "</AcceptableResponseSchema>"
        "</Request>"
        "</Autodiscover>"
    ).encode("utf-8")

    client = NtlmHttpClient(autodiscover_url, ssl_context=ssl_context)
    try:
        status, headers, body = client.request(
            "POST",
            req_xml,
            username=username,
            password=password,
            auth_mode=auth_mode,
            content_type="text/xml; charset=utf-8",
            timeout=timeout,
            max_bytes=MAX_DISCOVERY_XML_BYTES,
        )
        if status == 200 and body:
            parsed = parse_autodiscover_xml(body, email_domain=email_domain, check_dns=True)
            if parsed.get("ewsUrl"):
                return parsed["ewsUrl"]
            if parsed.get("redirectUrl"):
                target = validate_discovered_https_url(
                    parsed["redirectUrl"],
                    require_same_domain=domain_bound,
                    allowed_domains=hosted_allowlist,
                    check_dns=True,
                )
                return fetch_autodiscover_ews_url(
                    target,
                    email_address=email_address,
                    username=username,
                    password=password,
                    auth_mode=auth_mode,
                    ssl_context=ssl_context,
                    timeout=max(1.0, timeout * 0.6),
                    _depth=_depth + 1,
                )
        elif status in (301, 302, 307, 308):
            loc = headers.get("location", "")
            if loc:
                target = validate_discovered_https_url(
                    loc,
                    require_same_domain=domain_bound,
                    allowed_domains=hosted_allowlist,
                    check_dns=True,
                )
                return fetch_autodiscover_ews_url(
                    target,
                    email_address=email_address,
                    username=username,
                    password=password,
                    auth_mode=auth_mode,
                    ssl_context=ssl_context,
                    timeout=max(1.0, timeout * 0.6),
                    _depth=_depth + 1,
                )
    finally:
        client.close()
    return None
