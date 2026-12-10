"""Sonny link frames (protocol 2) for the link benchmarks and tests.

A frame is `[kind: u8][len: u32 BE][payload]`: kind 0 is one JSON value,
kind 1 is `[meta_len: u32 BE][JSON][raw bytes]`.
"""
import json
import struct

PROTOCOL = 2
FLAG_JSON = 0
FLAG_BINARY = 1

def encode_json(obj) -> bytes:
    payload = json.dumps(obj, separators=(',', ':')).encode()
    return struct.pack('>BI', FLAG_JSON, len(payload)) + payload

def encode_binary(meta, body: bytes) -> bytes:
    meta = json.dumps(meta, separators=(',', ':')).encode()
    return struct.pack('>BII', FLAG_BINARY, 4 + len(meta) + len(body), len(meta)) + meta + body

def _read_exact(reader, n: int) -> bytes:
    data = bytearray()
    while len(data) < n:
        chunk = reader.read(n - len(data))
        if not chunk:
            raise EOFError('link closed mid-frame')
        data += chunk
    return bytes(data)

def read_frame(reader):
    """The next frame's JSON and bytes, or None at the reader's end."""
    first = reader.read(1)
    if not first:
        return None
    kind, length = struct.unpack('>BI', first + _read_exact(reader, 4))
    payload = _read_exact(reader, length)
    if kind == FLAG_JSON:
        return json.loads(payload), b''
    if kind == FLAG_BINARY:
        (meta_len,) = struct.unpack('>I', payload[:4])
        return json.loads(payload[4:4 + meta_len]), payload[4 + meta_len:]
    raise ValueError(f'unknown link frame kind {kind}')
