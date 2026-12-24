#!/usr/bin/env python3
"""Zero-dependency pure-Python NTLMv2 (MS-NLMP) + TLS Channel Binding (RFC 5929 / EPA) HTTP client.

Implements:
- Pure-Python RFC 1320 MD4 (OpenSSL 3 removed MD4 from `hashlib`).
- Pure-Python ASN.1 DER signatureAlgorithm OID inspection for RFC 5929 `tls-server-end-point`.
- NTLMv2 Type 1 / Type 2 / Type 3 handshake with `MsvAvChannelBindings` (0x000A),
  `MsvAvTargetName` (0x0009, `HTTP/<host>`), `MsvAvFlags` (0x0006, MIC bit),
  server `MsvAvTimestamp` reuse, and 16-byte MIC (omitting `KEY_EXCH` so no RC4 is needed).
- Persistent keep-alive HTTP/1.1 connection management with safe HTTP Basic fallback,
  bounded response reading, and zero automatic credential-forwarding redirects.
"""

from __future__ import annotations

import base64
import contextlib
import email.utils
import hashlib
import hmac
import http.client
import re
import secrets
import socket
import ssl
import struct
import time
import urllib.parse
from dataclasses import dataclass, field
from datetime import timezone
from typing import Any, Dict, List, Optional, Sequence, Tuple

# ---------- NTLMSSP Constants (MS-NLMP) ----------

NTLMSSP_SIGNATURE = b"NTLMSSP\x00"
NTLMSSP_NEGOTIATE_UNICODE = 0x00000001
NTLMSSP_REQUEST_TARGET = 0x00000004
NTLMSSP_NEGOTIATE_NTLM = 0x00000200
NTLMSSP_NEGOTIATE_ALWAYS_SIGN = 0x00008000
NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY = 0x00080000
NTLMSSP_NEGOTIATE_TARGET_INFO = 0x00800000
NTLMSSP_NEGOTIATE_VERSION = 0x02000000
NTLMSSP_NEGOTIATE_128 = 0x20000000
NTLMSSP_NEGOTIATE_56 = 0x80000000

# Intentionally omit NTLMSSP_NEGOTIATE_KEY_EXCH (0x40000000) so ExportedSessionKey == SessionBaseKey.
TYPE1_FLAGS = (
    NTLMSSP_NEGOTIATE_UNICODE
    | NTLMSSP_REQUEST_TARGET
    | NTLMSSP_NEGOTIATE_NTLM
    | NTLMSSP_NEGOTIATE_ALWAYS_SIGN
    | NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY
    | NTLMSSP_NEGOTIATE_VERSION
    | NTLMSSP_NEGOTIATE_128
    | NTLMSSP_NEGOTIATE_56
)

# Windows 10.0 build 19041 NTLMSSP Revision 15 (8 bytes).
NTLMSSP_VERSION_BYTES = struct.pack("<BBHBBBB", 10, 0, 19041, 0, 0, 0, 15)

# AV_PAIR IDs (MS-NLMP 2.2.2.1)
AV_EOL = 0x0000
AV_NB_COMPUTER_NAME = 0x0001
AV_NB_DOMAIN_NAME = 0x0002
AV_DNS_COMPUTER_NAME = 0x0003
AV_DNS_DOMAIN_NAME = 0x0004
AV_DNS_TREE_NAME = 0x0005
AV_FLAGS = 0x0006
AV_TIMESTAMP = 0x0007
AV_SINGLE_HOST = 0x0008
AV_TARGET_NAME = 0x0009
AV_CHANNEL_BINDINGS = 0x000A

AV_FLAG_MIC_PRESENT = 0x00000002

# Epoch difference between 1601-01-01 (Windows FILETIME) and 1970-01-01 (Unix) in 100ns ticks.
_EPOCH_DIFF_100NS = 116444736000000000

# X.509 signatureAlgorithm OIDs mapped to RFC 5929 tls-server-end-point hash algorithms.
# RFC 5929 4.1: MD5 and SHA-1 map to SHA-256; SHA-384 -> sha384; SHA-512 -> sha512; default -> sha256.
_OID_SHA384 = frozenset({
    "1.2.840.113549.1.1.12",  # sha384WithRSAEncryption
    "1.2.840.10045.4.3.3",    # ecdsa-with-SHA384
    "2.16.840.1.101.3.4.3.3",  # dsa-with-sha384
})
_OID_SHA512 = frozenset({
    "1.2.840.113549.1.1.13",  # sha512WithRSAEncryption
    "1.2.840.10045.4.3.4",    # ecdsa-with-SHA512
    "2.16.840.1.101.3.4.3.4",  # dsa-with-sha512
})
_OID_RSASSA_PSS = "1.2.840.113549.1.1.10"
_OID_HASH_SHA384 = "2.16.840.1.101.3.4.2.2"
_OID_HASH_SHA512 = "2.16.840.1.101.3.4.2.3"


class NtlmError(Exception):
    """Base error for NTLM / EWS HTTP transport failures."""


class NtlmAuthError(NtlmError):
    """Raised when server rejects credentials with HTTP 401/403."""

    def __init__(self, message: str, *, status_code: int = 401, schemes: Sequence[str] = ()):
        super().__init__(message)
        self.status_code = status_code
        self.schemes = list(schemes)


class NtlmHttpStatusError(NtlmError):
    """Raised for non-2xx HTTP status codes (e.g. 302, 404, 429, 500, 503)."""

    def __init__(
        self,
        status_code: int,
        message: str,
        *,
        headers: Optional[Dict[str, str]] = None,
        body: bytes = b"",
    ):
        super().__init__(message)
        self.status_code = status_code
        self.headers = dict(headers or {})
        self.body = body


# ---------- Pure-Python RFC 1320 MD4 ----------


def _lrot32(val: int, bits: int) -> int:
    val &= 0xFFFFFFFF
    return ((val << bits) | (val >> (32 - bits))) & 0xFFFFFFFF


def md4_digest(data: bytes) -> bytes:
    """Compute a 16-byte RFC 1320 MD4 digest without relying on OpenSSL's legacy provider."""
    msg = bytearray(data)
    bit_len = (len(msg) * 8) & 0xFFFFFFFFFFFFFFFF
    msg.append(0x80)
    while (len(msg) % 64) != 56:
        msg.append(0)
    msg += struct.pack("<Q", bit_len)

    a = 0x67452301
    b = 0xEFCDAB89
    c = 0x98BADCFE
    d = 0x10325476

    for offset in range(0, len(msg), 64):
        x = struct.unpack_from("<16I", msg, offset)
        aa, bb, cc, dd = a, b, c, d

        # Round 1
        for i, s in (
            (0, 3), (1, 7), (2, 11), (3, 19),
            (4, 3), (5, 7), (6, 11), (7, 19),
            (8, 3), (9, 7), (10, 11), (11, 19),
            (12, 3), (13, 7), (14, 11), (15, 19),
        ):
            f = (b & c) | ((~b & 0xFFFFFFFF) & d)
            a = _lrot32(a + f + x[i], s)
            a, b, c, d = d, a, b, c

        # Round 2
        for i, s in (
            (0, 3), (4, 5), (8, 9), (12, 13),
            (1, 3), (5, 5), (9, 9), (13, 13),
            (2, 3), (6, 5), (10, 9), (14, 13),
            (3, 3), (7, 5), (11, 9), (15, 13),
        ):
            g = (b & c) | (b & d) | (c & d)
            a = _lrot32(a + g + x[i] + 0x5A827999, s)
            a, b, c, d = d, a, b, c

        # Round 3
        for i, s in (
            (0, 3), (8, 9), (4, 11), (12, 15),
            (2, 3), (10, 9), (6, 11), (14, 15),
            (1, 3), (9, 9), (5, 11), (13, 15),
            (3, 3), (11, 9), (7, 11), (15, 15),
        ):
            h = b ^ c ^ d
            a = _lrot32(a + h + x[i] + 0x6ED9EBA1, s)
            a, b, c, d = d, a, b, c

        a = (a + aa) & 0xFFFFFFFF
        b = (b + bb) & 0xFFFFFFFF
        c = (c + cc) & 0xFFFFFFFF
        d = (d + dd) & 0xFFFFFFFF

    return struct.pack("<4I", a, b, c, d)


# ---------- RFC 5929 tls-server-end-point Channel Binding ----------


def _der_read_tlv(buf: bytes, pos: int) -> Tuple[int, bytes, int]:
    """Read one ASN.1 DER tag-length-value element at `pos`."""
    if pos >= len(buf):
        raise ValueError("Truncated DER element")
    tag = buf[pos]
    pos += 1
    if pos >= len(buf):
        raise ValueError("Truncated DER length")
    first = buf[pos]
    pos += 1
    if first < 0x80:
        length = first
    else:
        num_octets = first & 0x7F
        if num_octets == 0 or num_octets > 4 or pos + num_octets > len(buf):
            raise ValueError("Unsupported DER length encoding")
        length = int.from_bytes(buf[pos : pos + num_octets], "big")
        pos += num_octets
    end = pos + length
    if end > len(buf):
        raise ValueError("DER element length exceeds buffer")
    return tag, buf[pos:end], end


def _der_decode_oid(raw: bytes) -> str:
    if not raw:
        return ""
    first = raw[0]
    parts = [str(first // 40), str(first % 40)]
    val = 0
    for b in raw[1:]:
        val = (val << 7) | (b & 0x7F)
        if not (b & 0x80):
            parts.append(str(val))
            val = 0
    return ".".join(parts)


def _cert_signature_hash_name(cert_der: bytes) -> str:
    """Return the RFC 5929 hash algorithm name ('sha256', 'sha384', or 'sha512') for a DER certificate."""
    try:
        tag, cert_seq, _ = _der_read_tlv(cert_der, 0)
        if tag != 0x30:
            return "sha256"
        # Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
        _, _tbs, pos = _der_read_tlv(cert_seq, 0)
        alg_tag, alg_seq, _ = _der_read_tlv(cert_seq, pos)
        if alg_tag != 0x30:
            return "sha256"
        oid_tag, oid_bytes, p2 = _der_read_tlv(alg_seq, 0)
        if oid_tag != 0x06:
            return "sha256"
        oid = _der_decode_oid(oid_bytes)
        if oid in _OID_SHA384:
            return "sha384"
        if oid in _OID_SHA512:
            return "sha512"
        if oid == _OID_RSASSA_PSS and p2 < len(alg_seq):
            # Inspect optional RSASSA-PSS-params [0] hashAlgorithm AlgorithmIdentifier
            ptag, pbody, _ = _der_read_tlv(alg_seq, p2)
            if ptag == 0x30 and pbody:
                ctag, cbody, _ = _der_read_tlv(pbody, 0)
                if ctag == 0xA0:
                    htag, hseq, _ = _der_read_tlv(cbody, 0)
                    if htag == 0x30:
                        hotag, hobytes, _ = _der_read_tlv(hseq, 0)
                        if hotag == 0x06:
                            hoid = _der_decode_oid(hobytes)
                            if hoid == _OID_HASH_SHA384:
                                return "sha384"
                            if hoid == _OID_HASH_SHA512:
                                return "sha512"
    except Exception:
        return "sha256"
    return "sha256"


def compute_channel_binding_hash(peer_cert_der: bytes) -> bytes:
    """Compute the 16-byte MD5 gss_channel_bindings_struct digest for MsvAvChannelBindings (0x000A)."""
    alg = _cert_signature_hash_name(peer_cert_der)
    cert_hash = hashlib.new(alg, peer_cert_der).digest()
    app_data = b"tls-server-end-point:" + cert_hash
    # gss_channel_bindings_struct: initiator_addrtype(0), initiator_len(0),
    # acceptor_addrtype(0), acceptor_len(0), application_data_length, application_data.
    cb_struct = struct.pack("<IIIII", 0, 0, 0, 0, len(app_data)) + app_data
    return hashlib.md5(cb_struct).digest()


# ---------- NTLM AV_PAIRs & Message Builders ----------


@dataclass
class NtlmChallenge:
    raw: bytes
    flags: int
    server_challenge: bytes
    target_name: str = ""
    target_info_raw: bytes = b""
    av_pairs: List[Tuple[int, bytes]] = field(default_factory=list)
    nb_domain: str = ""
    nb_computer: str = ""
    dns_domain: str = ""
    dns_computer: str = ""
    timestamp_bytes: Optional[bytes] = None


def parse_av_pairs(raw: bytes) -> List[Tuple[int, bytes]]:
    pairs: List[Tuple[int, bytes]] = []
    pos = 0
    while pos + 4 <= len(raw):
        av_id, av_len = struct.unpack_from("<HH", raw, pos)
        pos += 4
        if av_id == AV_EOL:
            break
        if pos + av_len > len(raw):
            break
        pairs.append((av_id, raw[pos : pos + av_len]))
        pos += av_len
    return pairs


def encode_av_pairs(pairs: Sequence[Tuple[int, bytes]]) -> bytes:
    chunks: List[bytes] = []
    for av_id, av_val in pairs:
        if av_id == AV_EOL:
            continue
        chunks.append(struct.pack("<HH", av_id, len(av_val)))
        chunks.append(av_val)
    chunks.append(struct.pack("<HH", AV_EOL, 0))
    return b"".join(chunks)


def split_ntlm_credentials(username: str) -> Tuple[str, str]:
    """Split `DOMAIN\\user` into `(DOMAIN, user)`. Keep UPN (`user@domain`) with empty domain."""
    clean = str(username or "").strip()
    if "\\" in clean:
        domain, user = clean.split("\\", 1)
        return domain.strip(), user.strip()
    return "", clean


def build_type1_message(domain: str = "", workstation: str = "") -> bytes:
    """Build an NTLMSSP Type 1 Negotiate message (with Version, omitting KEY_EXCH)."""
    flags = TYPE1_FLAGS
    dom_bytes = domain.encode("ascii", errors="ignore")
    ws_bytes = workstation.encode("ascii", errors="ignore")
    # Fixed header (32 bytes) + Version (8 bytes) = 40 bytes.
    payload_offset = 40
    dom_off = payload_offset
    ws_off = dom_off + len(dom_bytes)
    header = (
        NTLMSSP_SIGNATURE
        + struct.pack("<II", 1, flags)
        + struct.pack("<HHI", len(dom_bytes), len(dom_bytes), dom_off if dom_bytes else 0)
        + struct.pack("<HHI", len(ws_bytes), len(ws_bytes), ws_off if ws_bytes else 0)
        + NTLMSSP_VERSION_BYTES
    )
    return header + dom_bytes + ws_bytes


def parse_type2_message(raw: bytes) -> NtlmChallenge:
    """Parse an NTLMSSP Type 2 Challenge message, extracting ServerChallenge and TargetInfo AV_PAIRs."""
    if len(raw) < 32 or raw[:8] != NTLMSSP_SIGNATURE:
        raise NtlmError("Invalid NTLM Type 2 signature")
    msg_type = struct.unpack_from("<I", raw, 8)[0]
    if msg_type != 2:
        raise NtlmError(f"Expected NTLM message type 2, got {msg_type}")
    tname_len, _tname_max, tname_off = struct.unpack_from("<HHI", raw, 12)
    flags = struct.unpack_from("<I", raw, 20)[0]
    server_challenge = raw[24:32]

    target_name = ""
    if tname_len > 0 and tname_off + tname_len <= len(raw):
        enc = "utf-16-le" if (flags & NTLMSSP_NEGOTIATE_UNICODE) else "latin-1"
        target_name = raw[tname_off : tname_off + tname_len].decode(enc, errors="replace")

    target_info_raw = b""
    av_pairs: List[Tuple[int, bytes]] = []
    if (flags & NTLMSSP_NEGOTIATE_TARGET_INFO) and len(raw) >= 48:
        ti_len, _ti_max, ti_off = struct.unpack_from("<HHI", raw, 40)
        if ti_len > 0 and ti_off + ti_len <= len(raw):
            target_info_raw = raw[ti_off : ti_off + ti_len]
            av_pairs = parse_av_pairs(target_info_raw)

    nb_domain = ""
    nb_computer = ""
    dns_domain = ""
    dns_computer = ""
    timestamp_bytes: Optional[bytes] = None
    for av_id, av_val in av_pairs:
        if av_id == AV_NB_DOMAIN_NAME:
            nb_domain = av_val.decode("utf-16-le", errors="replace").strip()
        elif av_id == AV_NB_COMPUTER_NAME:
            nb_computer = av_val.decode("utf-16-le", errors="replace").strip()
        elif av_id == AV_DNS_DOMAIN_NAME:
            dns_domain = av_val.decode("utf-16-le", errors="replace").strip()
        elif av_id == AV_DNS_COMPUTER_NAME:
            dns_computer = av_val.decode("utf-16-le", errors="replace").strip()
        elif av_id == AV_TIMESTAMP and len(av_val) == 8:
            timestamp_bytes = av_val

    return NtlmChallenge(
        raw=raw,
        flags=flags,
        server_challenge=server_challenge,
        target_name=target_name,
        target_info_raw=target_info_raw,
        av_pairs=av_pairs,
        nb_domain=nb_domain,
        nb_computer=nb_computer,
        dns_domain=dns_domain,
        dns_computer=dns_computer,
        timestamp_bytes=timestamp_bytes,
    )


def _current_filetime_bytes() -> bytes:
    ticks = int(time.time() * 10_000_000) + _EPOCH_DIFF_100NS
    return struct.pack("<Q", ticks)


def build_type3_message(
    type1_raw: bytes,
    challenge: NtlmChallenge,
    username: str,
    password: str,
    *,
    target_hostname: str = "",
    peer_cert_der: Optional[bytes] = None,
    workstation: str = "",
    client_challenge: Optional[bytes] = None,
    timestamp_bytes: Optional[bytes] = None,
) -> bytes:
    """Build an NTLMv2 Type 3 Authenticate message with EPA channel bindings, SPN, and 16-byte MIC."""
    domain, user = split_ntlm_credentials(username)
    nt_hash = md4_digest(password.encode("utf-16-le"))
    identity = (user.upper() + domain).encode("utf-16-le")
    response_key_nt = hmac.new(nt_hash, identity, hashlib.md5).digest()

    c_chal = client_challenge if client_challenge is not None else secrets.token_bytes(8)
    if len(c_chal) != 8:
        raise ValueError("client_challenge must be exactly 8 bytes")

    ts = timestamp_bytes or challenge.timestamp_bytes or _current_filetime_bytes()
    has_server_ts = challenge.timestamp_bytes is not None

    # Build modified TargetInfo with MIC flag, SPN target name, and TLS channel binding hash.
    mod_pairs: List[Tuple[int, bytes]] = []
    existing_flags = 0
    for av_id, av_val in challenge.av_pairs:
        if av_id == AV_FLAGS and len(av_val) == 4:
            existing_flags = struct.unpack("<I", av_val)[0]
            continue
        if av_id in (AV_TARGET_NAME, AV_CHANNEL_BINDINGS, AV_EOL):
            continue
        mod_pairs.append((av_id, av_val))

    include_mic = bool(challenge.av_pairs) or peer_cert_der is not None or bool(target_hostname)
    if include_mic:
        mod_pairs.append((AV_FLAGS, struct.pack("<I", existing_flags | AV_FLAG_MIC_PRESENT)))
    if target_hostname:
        spn = f"HTTP/{target_hostname}".encode("utf-16-le")
        mod_pairs.append((AV_TARGET_NAME, spn))
    if peer_cert_der is not None:
        mod_pairs.append((AV_CHANNEL_BINDINGS, compute_channel_binding_hash(peer_cert_der)))

    target_info_mod = encode_av_pairs(mod_pairs) if mod_pairs else b""

    # NTLMv2 client blob (MS-NLMP 2.2.2.7)
    temp = (
        struct.pack("<BBHI", 1, 1, 0, 0)
        + ts
        + c_chal
        + struct.pack("<I", 0)
        + target_info_mod
        + struct.pack("<I", 0)
    )
    nt_proof_str = hmac.new(response_key_nt, challenge.server_challenge + temp, hashlib.md5).digest()
    nt_response = nt_proof_str + temp

    # MS-NLMP 3.3.2: if server supplied MsvAvTimestamp, LMv2 response is 24 zero bytes.
    if has_server_ts:
        lm_response = b"\x00" * 24
    else:
        lm_proof = hmac.new(response_key_nt, challenge.server_challenge + c_chal, hashlib.md5).digest()
        lm_response = lm_proof + c_chal

    session_base_key = hmac.new(response_key_nt, nt_proof_str, hashlib.md5).digest()

    neg_flags = TYPE1_FLAGS
    if target_info_mod:
        neg_flags |= NTLMSSP_NEGOTIATE_TARGET_INFO
    if challenge.flags & NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY:
        neg_flags |= NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY

    dom_bytes = domain.encode("utf-16-le")
    user_bytes = user.encode("utf-16-le")
    ws_bytes = workstation.encode("utf-16-le")
    enc_session_key = b""

    # Layout:
    #   0..64  : standard Type 3 header fields
    #  64..72  : Version (8 bytes, NTLMSSP_NEGOTIATE_VERSION)
    #  72..88  : MIC (16 bytes, zeroed before computing MIC)
    #  88..    : payload (domain, user, workstation, lm_response, nt_response, enc_session_key)
    payload_offset = 88 if include_mic else 72
    off_dom = payload_offset
    off_user = off_dom + len(dom_bytes)
    off_ws = off_user + len(user_bytes)
    off_lm = off_ws + len(ws_bytes)
    off_nt = off_lm + len(lm_response)
    off_sk = off_nt + len(nt_response)

    header = (
        NTLMSSP_SIGNATURE
        + struct.pack("<I", 3)
        + struct.pack("<HHI", len(lm_response), len(lm_response), off_lm)
        + struct.pack("<HHI", len(nt_response), len(nt_response), off_nt)
        + struct.pack("<HHI", len(dom_bytes), len(dom_bytes), off_dom)
        + struct.pack("<HHI", len(user_bytes), len(user_bytes), off_user)
        + struct.pack("<HHI", len(ws_bytes), len(ws_bytes), off_ws)
        + struct.pack("<HHI", len(enc_session_key), len(enc_session_key), off_sk)
        + struct.pack("<I", neg_flags)
        + NTLMSSP_VERSION_BYTES
    )
    payload = dom_bytes + user_bytes + ws_bytes + lm_response + nt_response + enc_session_key

    if not include_mic:
        return header + payload

    zero_mic = b"\x00" * 16
    type3_for_mic = header + zero_mic + payload
    mic = hmac.new(session_base_key, type1_raw + challenge.raw + type3_for_mic, hashlib.md5).digest()
    return header + mic + payload


# ---------- WWW-Authenticate Parsing & Persistent HTTP/1.1 Transport ----------


def parse_www_authenticate(header_values: Sequence[str]) -> List[str]:
    """Extract normalized authentication scheme names (e.g. ['negotiate', 'ntlm', 'basic']) from headers."""
    schemes: List[str] = []
    for raw in header_values or ():
        for part in str(raw).split(","):
            tok = part.strip()
            if not tok or "=" in tok.split(" ", 1)[0]:
                continue
            scheme = tok.split(" ", 1)[0].strip().lower()
            if scheme and scheme not in schemes:
                schemes.append(scheme)
    return schemes


def extract_ntlm_challenge_header(header_values: Sequence[str]) -> Optional[bytes]:
    """Extract raw NTLM Type 2 bytes from `WWW-Authenticate: NTLM <base64>` headers."""
    for raw in header_values or ():
        for part in str(raw).split(","):
            tok = part.strip()
            pieces = tok.split(None, 1)
            if len(pieces) == 2 and pieces[0].lower() == "ntlm":
                b64_part = pieces[1].strip()
                if b64_part and "=" not in b64_part.split(" ", 1)[0].rstrip("="):
                    try:
                        return base64.b64decode(b64_part)
                    except Exception:
                        continue
    return None


def _get_header_list(resp: http.client.HTTPResponse, name: str) -> List[str]:
    get_all = getattr(resp.headers, "get_all", None)
    if callable(get_all):
        vals = get_all(name)
        return [str(v) for v in (vals or ())]
    single = resp.getheader(name)
    return [single] if single else []


MAX_SESSION_COOKIES = 32
MAX_SINGLE_COOKIE_BYTES = 4096
MAX_COOKIE_HEADER_BYTES = 8192
_COOKIE_NAME_RE = re.compile(r"\A[!#$%&'*+\-.^_`|~0-9A-Za-z]{1,256}\Z")
_MAX_AGE_RE = re.compile(r"\A-?\d+\Z")


def _has_ascii_ctl(text: str) -> bool:
    return any(ord(ch) <= 0x1F or ord(ch) == 0x7F for ch in text)


def _cookie_pair_size(name: str, value: str) -> int:
    return len(name.encode("utf-8")) + 1 + len(value.encode("utf-8"))


def _cookie_header_size(cookies: Dict[str, str]) -> int:
    if not cookies:
        return 0
    return sum(_cookie_pair_size(k, v) for k, v in cookies.items()) + (2 * (len(cookies) - 1))


def _parse_set_cookie_header(raw: str, *, now_ts: Optional[float] = None) -> Optional[Tuple[str, Optional[str]]]:
    """Parse a single `Set-Cookie` header into `(name, value)` or `(name, None)` for deletion.

    Validates RFC 6265 cookie names, rejects ASCII control characters (`0x00..0x1F`, `0x7F`),
    enforces per-cookie byte caps, and honors `Max-Age <= 0` and past `Expires` deletions.
    """
    text = str(raw or "")
    if not text:
        return None
    parts = text.split(";")
    head = parts[0].strip()
    if "=" not in head:
        return None
    name, val = head.split("=", 1)
    name = name.strip()
    val = val.strip()
    if not _COOKIE_NAME_RE.fullmatch(name) or _has_ascii_ctl(val):
        return None
    if _cookie_pair_size(name, val) > MAX_SINGLE_COOKIE_BYTES:
        return None

    now = time.time() if now_ts is None else float(now_ts)
    has_max_age = False
    should_delete = False
    for attr in parts[1:]:
        piece = attr.strip()
        if "=" not in piece:
            continue
        ak, av = piece.split("=", 1)
        ak_low = ak.strip().lower()
        av_clean = av.strip()
        if ak_low == "max-age" and _MAX_AGE_RE.fullmatch(av_clean):
            has_max_age = True
            should_delete = int(av_clean) <= 0
        elif ak_low == "expires" and not has_max_age and av_clean:
            try:
                dt = email.utils.parsedate_to_datetime(av_clean)
                if dt.tzinfo is None:
                    dt = dt.replace(tzinfo=timezone.utc)
                if dt.timestamp() <= now:
                    should_delete = True
            except Exception:
                pass

    if should_delete:
        return (name, None)
    return (name, val)


def _apply_cookie_header(headers: Dict[str, str], session_cookies: Dict[str, str]) -> None:
    """Merge session affinity cookies into `headers`, removing all case variants of `Cookie`."""
    if not session_cookies:
        return
    cookie_keys = [k for k in list(headers.keys()) if k.lower() == "cookie"]
    merged: Dict[str, str] = {}
    for ck in cookie_keys:
        raw_val = headers.pop(ck, "")
        for part in str(raw_val).split(";"):
            part = part.strip()
            if "=" not in part:
                continue
            k, v = part.split("=", 1)
            k = k.strip()
            v = v.strip()
            if _COOKIE_NAME_RE.fullmatch(k) and not _has_ascii_ctl(v) and _cookie_pair_size(k, v) <= MAX_SINGLE_COOKIE_BYTES:
                merged[k] = v
    for k, v in session_cookies.items():
        if _COOKIE_NAME_RE.fullmatch(k) and not _has_ascii_ctl(v) and _cookie_pair_size(k, v) <= MAX_SINGLE_COOKIE_BYTES:
            merged.pop(k, None)
            merged[k] = v
    while len(merged) > MAX_SESSION_COOKIES or (len(merged) > 1 and _cookie_header_size(merged) > MAX_COOKIE_HEADER_BYTES):
        merged.pop(next(iter(merged)))
    if merged:
        headers["Cookie"] = "; ".join(f"{k}={v}" for k, v in merged.items())


def _read_bounded_response(resp: http.client.HTTPResponse, max_bytes: int) -> bytes:
    chunks: List[bytes] = []
    total = 0
    while True:
        chunk = resp.read(min(65536, max_bytes - total + 1))
        if not chunk:
            break
        total += len(chunk)
        if total > max_bytes:
            raise NtlmError(f"HTTP response exceeded maximum allowed size ({max_bytes} bytes)")
        chunks.append(chunk)
    return b"".join(chunks)


def _extract_peer_cert_der(conn: http.client.HTTPConnection) -> Optional[bytes]:
    sock = getattr(conn, "sock", None)
    if sock is None:
        return None
    getpeercert = getattr(sock, "getpeercert", None)
    if not callable(getpeercert):
        return None
    try:
        der = getpeercert(binary_form=True)
        return bytes(der) if isinstance(der, (bytes, bytearray)) and der else None
    except Exception:
        return None


def _basic_auth_header(username: str, password: str) -> str:
    raw = f"{username}:{password}".encode("utf-8")
    return "Basic " + base64.b64encode(raw).decode("ascii")


class NtlmHttpClient:
    """Keep-alive HTTP/1.1 client supporting NTLMv2 (+ TLS EPA/CBT) and HTTP Basic auth."""

    def __init__(
        self,
        base_url: str,
        *,
        ssl_context: Optional[ssl.SSLContext] = None,
        user_agent: str = "YiConsole-Email/1.0",
    ) -> None:
        parsed = urllib.parse.urlparse(base_url)
        scheme = parsed.scheme.lower()
        if scheme not in ("https", "http"):
            raise ValueError(f"Unsupported URL scheme: {scheme!r}")
        if not parsed.hostname:
            raise ValueError(f"URL missing hostname: {base_url!r}")
        self.scheme = scheme
        self.hostname = parsed.hostname
        self.port = parsed.port or (443 if scheme == "https" else 80)
        self.default_path = parsed.path or "/"
        if parsed.query:
            self.default_path = f"{self.default_path}?{parsed.query}"
        self.ssl_context = ssl_context or (ssl.create_default_context() if scheme == "https" else None)
        self.user_agent = user_agent
        self._conn: Optional[http.client.HTTPConnection] = None
        self._authenticated_ntlm: bool = False
        self._session_cookies: Dict[str, str] = {}
        self._saw_fresh_auth: bool = False

    def consume_fresh_auth_flag(self) -> bool:
        """Return True if a fresh NTLM Type 3 or Basic auth succeeded since the last call, then reset."""
        val = self._saw_fresh_auth
        self._saw_fresh_auth = False
        return val

    def _update_session_cookies(self, resp: http.client.HTTPResponse, *, now_ts: Optional[float] = None) -> None:
        """Update bounded per-connection affinity cookies from `Set-Cookie` headers."""
        for raw in _get_header_list(resp, "Set-Cookie"):
            parsed = _parse_set_cookie_header(raw, now_ts=now_ts)
            if parsed is None:
                continue
            name, val = parsed
            if val is None:
                self._session_cookies.pop(name, None)
                continue
            self._session_cookies.pop(name, None)
            self._session_cookies[name] = val
            while len(self._session_cookies) > MAX_SESSION_COOKIES or (
                len(self._session_cookies) > 1 and _cookie_header_size(self._session_cookies) > MAX_COOKIE_HEADER_BYTES
            ):
                self._session_cookies.pop(next(iter(self._session_cookies)))

    def _open_connection(self, timeout: float) -> http.client.HTTPConnection:
        self.close()
        if self.scheme == "https":
            conn: http.client.HTTPConnection = http.client.HTTPSConnection(
                self.hostname,
                self.port,
                timeout=timeout,
                context=self.ssl_context,
            )
        else:
            conn = http.client.HTTPConnection(self.hostname, self.port, timeout=timeout)
        self._conn = conn
        self._authenticated_ntlm = False
        self._session_cookies = {}
        self._saw_fresh_auth = False
        return conn

    def _ensure_connection(self, timeout: float) -> http.client.HTTPConnection:
        if self._conn is not None and getattr(self._conn, "sock", None) is not None:
            with contextlib.suppress(Exception):
                self._conn.sock.settimeout(timeout)
            return self._conn
        return self._open_connection(timeout)

    def close(self) -> None:
        conn = self._conn
        self._conn = None
        self._authenticated_ntlm = False
        self._session_cookies = {}
        if conn is not None:
            with contextlib.suppress(Exception):
                conn.close()

    def probe_unauthenticated(
        self,
        *,
        path: Optional[str] = None,
        timeout: float = 3.0,
        fetch_ntlm_challenge: bool = False,
    ) -> Dict[str, Any]:
        """Unauthenticated probe returning status, WWW-Authenticate schemes, Location, and optional Type 2 info."""
        req_path = path or self.default_path
        conn = self._open_connection(timeout)
        try:
            headers = {
                "User-Agent": self.user_agent,
                "Connection": "keep-alive",
            }
            conn.request("GET", req_path, headers=headers)
            resp = conn.getresponse()
            _ = _read_bounded_response(resp, 64 * 1024)
            www_auth = _get_header_list(resp, "WWW-Authenticate")
            schemes = parse_www_authenticate(www_auth)
            result: Dict[str, Any] = {
                "status": resp.status,
                "schemes": schemes,
                "location": resp.getheader("Location") or "",
                "server": resp.getheader("Server") or "",
                "date": resp.getheader("Date") or "",
                "contentType": resp.getheader("Content-Type") or "",
                "challenge": None,
            }
            if fetch_ntlm_challenge and resp.status == 401 and "ntlm" in schemes:
                if resp.will_close:
                    conn = self._open_connection(timeout)
                type1 = build_type1_message()
                t1_b64 = base64.b64encode(type1).decode("ascii")
                conn.request(
                    "GET",
                    req_path,
                    headers={
                        "User-Agent": self.user_agent,
                        "Connection": "keep-alive",
                        "Authorization": f"NTLM {t1_b64}",
                    },
                )
                resp2 = conn.getresponse()
                _ = _read_bounded_response(resp2, 64 * 1024)
                chal_raw = extract_ntlm_challenge_header(_get_header_list(resp2, "WWW-Authenticate"))
                if chal_raw:
                    with contextlib.suppress(NtlmError):
                        result["challenge"] = parse_type2_message(chal_raw)
            return result
        finally:
            self.close()

    def request(
        self,
        method: str,
        body: bytes = b"",
        *,
        path: Optional[str] = None,
        username: str,
        password: str,
        auth_mode: str = "auto",
        content_type: str = "text/xml; charset=utf-8",
        timeout: float = 15.0,
        max_bytes: int = 8 * 1024 * 1024,
        extra_headers: Optional[Dict[str, str]] = None,
    ) -> Tuple[int, Dict[str, str], bytes]:
        """Execute an authenticated HTTP/1.1 request over NTLMv2 (+ EPA) or Basic Auth.

        Never follows 3xx redirects automatically and never retries HTTP 401 after sending credentials.
        """
        req_path = path or self.default_path
        mode = (auth_mode or "auto").strip().lower()
        deadline = time.monotonic() + max(0.5, float(timeout))

        def _rem() -> float:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError("timed out")
            return max(0.2, rem)

        base_headers: Dict[str, str] = {
            "User-Agent": self.user_agent,
            "Connection": "keep-alive",
        }
        if content_type:
            base_headers["Content-Type"] = content_type
        if extra_headers:
            base_headers.update(extra_headers)

        # Fast path: reuse an already NTLM-authenticated keep-alive connection.
        if mode in ("auto", "ntlm") and self._authenticated_ntlm and self._conn is not None:
            try:
                conn = self._ensure_connection(_rem())
                hdrs = dict(base_headers)
                _apply_cookie_header(hdrs, self._session_cookies)
                hdrs["Content-Length"] = str(len(body))
                conn.request(method, req_path, body=body, headers=hdrs)
                resp = conn.getresponse()
                data = _read_bounded_response(resp, max_bytes)
                resp_hdrs = {k.lower(): v for k, v in resp.getheaders()}
                self._update_session_cookies(resp)
                if resp.will_close:
                    self.close()
                if resp.status != 401:
                    return resp.status, resp_hdrs, data
                # Server invalidated NTLM context (e.g. idle reset); fall through to fresh handshake once.
                self.close()
            except NtlmError:
                self.close()
                raise
            except (http.client.HTTPException, OSError):
                self.close()

        # Explicit Basic Auth path (single round-trip).
        if mode == "basic":
            conn = self._open_connection(_rem())
            try:
                hdrs = dict(base_headers)
                hdrs["Authorization"] = _basic_auth_header(username, password)
                hdrs["Content-Length"] = str(len(body))
                conn.request(method, req_path, body=body, headers=hdrs)
                resp = conn.getresponse()
                data = _read_bounded_response(resp, max_bytes)
            except Exception:
                self.close()
                raise
            resp_hdrs = {k.lower(): v for k, v in resp.getheaders()}
            schemes = parse_www_authenticate(_get_header_list(resp, "WWW-Authenticate"))
            if resp.will_close:
                self.close()
            if resp.status in (401, 403):
                self._saw_fresh_auth = False
                self.close()
                raise NtlmAuthError(
                    f"HTTP {resp.status} authentication failed (Basic)",
                    status_code=resp.status,
                    schemes=schemes,
                )
            self._saw_fresh_auth = 200 <= resp.status < 300
            return resp.status, resp_hdrs, data

        # NTLM / Auto path: start with Type 1 (0 credentials sent, Content-Length: 0).
        conn = self._open_connection(_rem())
        type1 = build_type1_message()
        t1_headers = dict(base_headers)
        t1_headers["Authorization"] = "NTLM " + base64.b64encode(type1).decode("ascii")
        t1_headers["Content-Length"] = "0"
        try:
            conn.request(method, req_path, body=b"", headers=t1_headers)
            resp1 = conn.getresponse()
            body1 = _read_bounded_response(resp1, min(max_bytes, 512 * 1024))
        except Exception:
            self.close()
            raise
        www_auth1 = _get_header_list(resp1, "WWW-Authenticate")
        schemes1 = parse_www_authenticate(www_auth1)

        if resp1.status != 401:
            resp_hdrs1 = {k.lower(): v for k, v in resp1.getheaders()}
            if resp1.will_close:
                self.close()
            return resp1.status, resp_hdrs1, body1

        chal_raw = extract_ntlm_challenge_header(www_auth1)
        if chal_raw is None:
            # Server does not support NTLM; fall back to Basic if mode == 'auto' and Basic advertised.
            if mode == "auto" and "basic" in schemes1:
                self.close()
                return self.request(
                    method,
                    body,
                    path=req_path,
                    username=username,
                    password=password,
                    auth_mode="basic",
                    content_type=content_type,
                    timeout=_rem(),
                    max_bytes=max_bytes,
                    extra_headers=extra_headers,
                )
            self.close()
            raise NtlmAuthError(
                f"Server did not provide an NTLM challenge (HTTP 401, schemes={schemes1})",
                status_code=401,
                schemes=schemes1,
            )

        if resp1.will_close:
            self.close()
            raise NtlmError("Server closed connection after NTLM Type 2 challenge; keep-alive is required")

        # Preserve any L7 load-balancer affinity cookies emitted on the Type 2 401 response.
        self._update_session_cookies(resp1)

        challenge = parse_type2_message(chal_raw)
        peer_cert = _extract_peer_cert_der(conn) if self.scheme == "https" else None
        type3 = build_type3_message(
            type1,
            challenge,
            username,
            password,
            target_hostname=self.hostname,
            peer_cert_der=peer_cert,
        )

        # Send Type 3 + actual request body on the exact same keep-alive socket.
        with contextlib.suppress(Exception):
            if conn.sock is not None:
                conn.sock.settimeout(_rem())
        t3_headers = dict(base_headers)
        _apply_cookie_header(t3_headers, self._session_cookies)
        t3_headers["Authorization"] = "NTLM " + base64.b64encode(type3).decode("ascii")
        t3_headers["Content-Length"] = str(len(body))
        try:
            conn.request(method, req_path, body=body, headers=t3_headers)
            resp3 = conn.getresponse()
            data3 = _read_bounded_response(resp3, max_bytes)
        except Exception:
            self.close()
            raise
        resp_hdrs3 = {k.lower(): v for k, v in resp3.getheaders()}
        schemes3 = parse_www_authenticate(_get_header_list(resp3, "WWW-Authenticate"))

        if resp3.status in (401, 403):
            self._saw_fresh_auth = False
            self.close()
            raise NtlmAuthError(
                f"HTTP {resp3.status} authentication failed (NTLMv2)",
                status_code=resp3.status,
                schemes=schemes3,
            )

        self._saw_fresh_auth = 200 <= resp3.status < 300
        self._update_session_cookies(resp3)
        if resp3.will_close:
            self.close()
        else:
            self._authenticated_ntlm = True
        return resp3.status, resp_hdrs3, data3
