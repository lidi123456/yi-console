"""Minimal zero-dependency protobuf codec for Feishu/Lark Open Platform WebSocket `pbbp2.Frame`.

Wire definition (from official Feishu/Lark SDK `pbbp2.proto`):
  message Header {
    required string key = 1;
    required string value = 2;
  }
  message Frame {
    required uint64 SeqID = 1;
    required uint64 LogID = 2;
    required int32 service = 3;
    required int32 method = 4;        // 0 = control (ping/pong), 1 = data (event/card)
    repeated Header headers = 5;
    optional string payload_encoding = 6;
    optional string payload_type = 7;
    optional bytes payload = 8;
    optional string LogIDNew = 9;
  }
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Dict, List, Tuple


def _encode_varint(val: int) -> bytes:
    if val < 0:
        val &= (1 << 64) - 1
    out = bytearray()
    while True:
        b = val & 0x7F
        val >>= 7
        if val:
            out.append(b | 0x80)
        else:
            out.append(b)
            break
    return bytes(out)


def _decode_varint(buf: bytes, pos: int) -> Tuple[int, int]:
    shift = 0
    val = 0
    count = 0
    n = len(buf)
    while pos < n:
        if count >= 10:
            raise ValueError("varint too long")
        b = buf[pos]
        pos += 1
        count += 1
        if count == 10 and (b & 0xFE) != 0:
            raise ValueError("varint too long")
        val |= (b & 0x7F) << shift
        if not (b & 0x80):
            return val, pos
        shift += 7
        if shift >= 64:
            raise ValueError("varint too long")
    raise ValueError("Truncated varint in protobuf frame")


def _decode_int32(val: int) -> int:
    val &= 0xFFFFFFFF
    if val >= 0x80000000:
        val -= 0x100000000
    return val


def _encode_bytes(field_no: int, data: bytes) -> bytes:
    tag = (field_no << 3) | 2
    return _encode_varint(tag) + _encode_varint(len(data)) + data


def _encode_varint_field(field_no: int, val: int) -> bytes:
    tag = (field_no << 3) | 0
    return _encode_varint(tag) + _encode_varint(val)


@dataclass
class Frame:
    seq_id: int = 0
    log_id: int = 0
    service: int = 0
    method: int = 0
    headers: List[Tuple[str, str]] = field(default_factory=list)
    payload_encoding: str = ""
    payload_type: str = ""
    payload: bytes = b""
    log_id_new: str = ""

    def header_map(self) -> Dict[str, str]:
        return {k: v for k, v in self.headers}

    def encode(self) -> bytes:
        parts = [
            _encode_varint_field(1, self.seq_id),
            _encode_varint_field(2, self.log_id),
            _encode_varint_field(3, self.service),
            _encode_varint_field(4, self.method),
        ]
        for k, v in self.headers:
            h = _encode_bytes(1, k.encode("utf-8")) + _encode_bytes(2, v.encode("utf-8"))
            parts.append(_encode_bytes(5, h))
        if self.payload_encoding:
            parts.append(_encode_bytes(6, self.payload_encoding.encode("utf-8")))
        if self.payload_type:
            parts.append(_encode_bytes(7, self.payload_type.encode("utf-8")))
        if self.payload:
            parts.append(_encode_bytes(8, self.payload))
        if self.log_id_new:
            parts.append(_encode_bytes(9, self.log_id_new.encode("utf-8")))
        return b"".join(parts)

    @classmethod
    def decode(cls, buf: bytes) -> "Frame":
        f = cls()
        pos = 0
        n = len(buf)
        while pos < n:
            tag, pos = _decode_varint(buf, pos)
            field_no = tag >> 3
            wire_type = tag & 0x07
            if wire_type == 0:
                val, pos = _decode_varint(buf, pos)
                if field_no == 1:
                    f.seq_id = val
                elif field_no == 2:
                    f.log_id = val
                elif field_no == 3:
                    f.service = _decode_int32(val)
                elif field_no == 4:
                    f.method = _decode_int32(val)
            elif wire_type == 2:
                length, pos = _decode_varint(buf, pos)
                if pos + length > n:
                    raise ValueError("truncated protobuf frame")
                raw = buf[pos : pos + length]
                pos += length
                if field_no == 5:
                    k, v = _decode_header(raw)
                    f.headers.append((k, v))
                elif field_no == 6:
                    f.payload_encoding = raw.decode("utf-8", errors="replace")
                elif field_no == 7:
                    f.payload_type = raw.decode("utf-8", errors="replace")
                elif field_no == 8:
                    f.payload = raw
                elif field_no == 9:
                    f.log_id_new = raw.decode("utf-8", errors="replace")
            elif wire_type == 1:
                if pos + 8 > n:
                    raise ValueError("truncated protobuf frame")
                pos += 8
            elif wire_type == 5:
                if pos + 4 > n:
                    raise ValueError("truncated protobuf frame")
                pos += 4
            else:
                raise ValueError(f"Unsupported protobuf wire type {wire_type}")
        return f


def _decode_header(buf: bytes) -> Tuple[str, str]:
    k = ""
    v = ""
    pos = 0
    n = len(buf)
    while pos < n:
        tag, pos = _decode_varint(buf, pos)
        field_no = tag >> 3
        wire_type = tag & 0x07
        if wire_type == 2:
            length, pos = _decode_varint(buf, pos)
            if pos + length > n:
                raise ValueError("truncated protobuf frame")
            raw = buf[pos : pos + length]
            pos += length
            if field_no == 1:
                k = raw.decode("utf-8", errors="replace")
            elif field_no == 2:
                v = raw.decode("utf-8", errors="replace")
        elif wire_type == 0:
            _, pos = _decode_varint(buf, pos)
        elif wire_type == 1:
            if pos + 8 > n:
                raise ValueError("truncated protobuf frame")
            pos += 8
        elif wire_type == 5:
            if pos + 4 > n:
                raise ValueError("truncated protobuf frame")
            pos += 4
        else:
            raise ValueError(f"Unsupported protobuf wire type {wire_type}")
    return k, v
