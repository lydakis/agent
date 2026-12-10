"""PROTOCOL = 2 binary + zstd framing helpers for Sonny link benchmarks."""
import ctypes
import ctypes.util
import json
import struct
import subprocess

PROTOCOL = 2
FLAG_JSON = 0x00
FLAG_JSON_ZSTD = 0x01
FLAG_BINARY = 0x02
FLAG_BINARY_ZSTD = 0x03

_LIBZSTD = None


def _load_libzstd():
    global _LIBZSTD
    if _LIBZSTD is not None:
        return _LIBZSTD
    name = ctypes.util.find_library('zstd')
    if not name:
        _LIBZSTD = False
        return False
    lib = ctypes.CDLL(name)
    lib.ZSTD_createDStream.restype = ctypes.c_void_p
    lib.ZSTD_freeDStream.argtypes = [ctypes.c_void_p]
    lib.ZSTD_initDStream.argtypes = [ctypes.c_void_p]
    lib.ZSTD_initDStream.restype = ctypes.c_size_t
    lib.ZSTD_decompressStream.argtypes = [
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]
    lib.ZSTD_decompressStream.restype = ctypes.c_size_t
    lib.ZSTD_isError.argtypes = [ctypes.c_size_t]
    lib.ZSTD_isError.restype = ctypes.c_uint
    lib.ZSTD_DStreamOutSize.restype = ctypes.c_size_t
    _LIBZSTD = lib
    return lib


class _ZstdBuffer(ctypes.Structure):
    _fields_ = [
        ('src', ctypes.c_void_p),
        ('size', ctypes.c_size_t),
        ('pos', ctypes.c_size_t),
    ]


def decompress_zstd(data: bytes) -> bytes:
    try:
        from compression import zstd as std_zstd  # Python 3.14+
        return std_zstd.decompress(data)
    except ImportError:
        pass
    try:
        import zstandard  # optional third-party
        return zstandard.ZstdDecompressor().decompress(data)
    except ImportError:
        pass
    lib = _load_libzstd()
    if lib:
        dstream = lib.ZSTD_createDStream()
        if not dstream:
            raise RuntimeError('ZSTD_createDStream failed')
        try:
            lib.ZSTD_initDStream(dstream)
            in_buf = _ZstdBuffer(ctypes.cast(data, ctypes.c_void_p), len(data), 0)
            out_chunk = ctypes.create_string_buffer(lib.ZSTD_DStreamOutSize())
            out_parts = []
            while in_buf.pos < in_buf.size:
                out_buf = _ZstdBuffer(ctypes.addressof(out_chunk), len(out_chunk), 0)
                ret = lib.ZSTD_decompressStream(
                    dstream, ctypes.byref(out_buf), ctypes.byref(in_buf)
                )
                if lib.ZSTD_isError(ret):
                    raise ValueError(f'zstd decompression error: {ret}')
                if out_buf.pos:
                    out_parts.append(out_chunk.raw[:out_buf.pos])
                if ret == 0:
                    break
            return b''.join(out_parts)
        finally:
            lib.ZSTD_freeDStream(dstream)
    return subprocess.check_output(['zstd', '-dc'], input=data)


def encode_json(obj) -> bytes:
    payload = json.dumps(obj, separators=(',', ':')).encode()
    return struct.pack('>BI', FLAG_JSON, len(payload)) + payload


def encode_binary(meta, body: bytes) -> bytes:
    meta_bytes = json.dumps(meta, separators=(',', ':')).encode()
    payload_len = 4 + len(meta_bytes) + len(body)
    return struct.pack('>BII', FLAG_BINARY, payload_len, len(meta_bytes)) + meta_bytes + body


def _read_exact(reader, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = reader.read(n - len(buf))
        if not chunk:
            if not buf:
                return b''
            raise EOFError('unexpected EOF mid-frame')
        buf.extend(chunk)
    return bytes(buf)


def read_frame(reader):
    """Read one PROTOCOL = 2 frame, returning (meta_obj, raw_bin) or None at EOF."""
    header = _read_exact(reader, 5)
    if not header:
        return None
    flags, length = struct.unpack('>BI', header)
    payload = _read_exact(reader, length) if length else b''
    if flags == FLAG_JSON:
        return json.loads(payload), b''
    if flags == FLAG_JSON_ZSTD:
        return json.loads(decompress_zstd(payload)), b''
    if flags in (FLAG_BINARY, FLAG_BINARY_ZSTD):
        (meta_len,) = struct.unpack('>I', payload[:4])
        meta = json.loads(payload[4:4 + meta_len])
        body = payload[4 + meta_len:]
        if flags == FLAG_BINARY_ZSTD:
            body = decompress_zstd(body)
        return meta, body
    raise ValueError(f'unknown link frame flags: {flags:#x}')
