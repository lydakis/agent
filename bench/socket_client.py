"""Synthetic lifecycle controller: one daemon, one socket follower per bot.

Controllers live in the benchmark observer, outside the measured target tree.
The target includes the daemon and its tool descendants, not CLI processes.
"""
import ctypes
import ctypes.util
import json
from pathlib import Path
import queue
import socket
import struct
import subprocess
import tempfile
import threading
import time

from .runtime_client import Client, number, serve_args
from .targets import clean_env

_WIRE_COMPRESS_MIN = 192
_WIRE_MAX_FRAME = 8 << 20


def _load_zstd_codec():
    """Return a factory () -> (compress, decompress) for level-1 zstd frames,
    using stdlib compression.zstd, python-zstandard, or system libzstd."""
    try:
        from compression import zstd as _stdlib_zstd  # type: ignore[import-not-found]

        def _make_stdlib():
            def compress(data):
                return _stdlib_zstd.compress(data, level=1)

            def decompress(data, limit):
                out = _stdlib_zstd.decompress(data)
                if len(out) > limit:
                    raise ValueError('zstd frame exceeds limit')
                return out

            return compress, decompress

        return _make_stdlib
    except ImportError:
        pass
    try:
        import zstandard as _zstandard  # type: ignore[import-not-found]

        def _make_zstandard():
            cctx = _zstandard.ZstdCompressor(level=1)
            dctx = _zstandard.ZstdDecompressor()
            return cctx.compress, lambda data, limit: dctx.decompress(data, max_output_size=limit)

        return _make_zstandard
    except ImportError:
        pass
    name = ctypes.util.find_library('zstd')
    if not name:
        return None
    try:
        lib = ctypes.CDLL(name)
        lib.ZSTD_compressBound.argtypes = [ctypes.c_size_t]
        lib.ZSTD_compressBound.restype = ctypes.c_size_t
        lib.ZSTD_compress.argtypes = [
            ctypes.c_void_p,
            ctypes.c_size_t,
            ctypes.c_void_p,
            ctypes.c_size_t,
            ctypes.c_int,
        ]
        lib.ZSTD_compress.restype = ctypes.c_size_t
        lib.ZSTD_getFrameContentSize.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        lib.ZSTD_getFrameContentSize.restype = ctypes.c_ulonglong
        lib.ZSTD_decompress.argtypes = [
            ctypes.c_void_p,
            ctypes.c_size_t,
            ctypes.c_void_p,
            ctypes.c_size_t,
        ]
        lib.ZSTD_decompress.restype = ctypes.c_size_t
        lib.ZSTD_isError.argtypes = [ctypes.c_size_t]
        lib.ZSTD_isError.restype = ctypes.c_uint
    except (OSError, AttributeError):
        return None
    unknown = (1 << 64) - 1
    error_val = (1 << 64) - 2

    def compress(data):
        cap = lib.ZSTD_compressBound(len(data))
        out = ctypes.create_string_buffer(cap)
        n = lib.ZSTD_compress(out, cap, data, len(data), 1)
        if lib.ZSTD_isError(n):
            raise ValueError('zstd compress error')
        return out.raw[:n]

    def decompress(data, limit):
        sz = lib.ZSTD_getFrameContentSize(data, len(data))
        if sz in (unknown, error_val) or sz > limit:
            raise ValueError('invalid or oversized zstd frame')
        out = ctypes.create_string_buffer(sz)
        n = lib.ZSTD_decompress(out, sz, data, len(data))
        if lib.ZSTD_isError(n):
            raise ValueError('zstd decompress error')
        return out.raw[:n]

    return lambda: (compress, decompress)


_ZSTD_CODEC = _load_zstd_codec()


def _read_exact(stream, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            return None if not buf else (_ for _ in ()).throw(EOFError('truncated wire frame'))
        buf.extend(chunk)
    return bytes(buf)


class _FramedSocket:
    """Wraps a connected Unix socket once `wire: zstd` framing is active so
    callers that write JSONL lines directly via `conn.socket.sendall(...)`
    transparently emit valid wire frames."""

    def __init__(self, raw_socket, encode):
        self._raw = raw_socket
        self._encode = encode

    def sendall(self, data):
        if data:
            self._raw.sendall(self._encode(data))

    def __getattr__(self, name):
        return getattr(self._raw, name)


class Connection:
    receive = Client.receive
    finished = Client.finished

    def __init__(self, path, *, retain_durable=True):
        self.retain_durable = retain_durable
        self._raw_socket = socket.socket(socket.AF_UNIX)
        self.socket = self._raw_socket
        try:
            self._raw_socket.connect(str(path))
            self.reader = self._raw_socket.makefile('rb')
        except BaseException:
            self._raw_socket.close()
            raise
        self.queue, self.saved, self.durable = queue.Queue(), [], []
        self.next_id = 0
        self.framed = False
        self._compress = None
        self._decompress = None
        self.worker = None

        try:
            self._raw_socket.settimeout(5)
            while True:
                line = self.reader.readline()
                if not line:
                    raise EOFError('daemon disconnected before ready')
                event = json.loads(line)
                if event.get('event') == 'ready':
                    self.ready = event
                    break
                self.record(event)
            if _ZSTD_CODEC is not None and self.ready.get('wire') == 'zstd':
                self.next_id += 1
                hello_id = self.next_id
                self._raw_socket.sendall(
                    (json.dumps({'id': hello_id, 'op': 'hello', 'wire': 'zstd'}) + '\n').encode()
                )
                while True:
                    line = self.reader.readline()
                    if not line:
                        raise EOFError('daemon disconnected during hello')
                    event = json.loads(line)
                    if event.get('id') == hello_id:
                        if 'error' not in event:
                            self.framed = True
                            self._compress, self._decompress = _ZSTD_CODEC()
                            self.socket = _FramedSocket(self._raw_socket, self._encode_wire)
                        break
                    self.record(event)
            self._raw_socket.settimeout(None)
        except Exception:
            self.close()
            raise

        def read():
            try:
                if not self.framed:
                    for line in self.reader:
                        event = json.loads(line)
                        self.record(event)
                else:
                    while True:
                        header = _read_exact(self.reader, 5)
                        if header is None:
                            break
                        flags, length = struct.unpack('>BI', header)
                        if flags not in (0, 1) or length > _WIRE_MAX_FRAME:
                            break
                        payload = _read_exact(self.reader, length) if length else b''
                        if payload is None:
                            break
                        raw = payload if flags == 0 else self._decompress(payload, _WIRE_MAX_FRAME)
                        for line in raw.splitlines():
                            if line:
                                self.record(json.loads(line))
            except (OSError, ValueError, EOFError):
                pass
            finally:
                self.queue.put(None)

        self.worker = threading.Thread(target=read, daemon=True)
        self.worker.start()

    def record(self, event):
        if self.retain_durable and 'cursor' in event and event.get('event') != 'follow_live':
            self.durable.append(event.copy())
        if event.get('event') == 'turn_finished':
            event['_received_at'] = time.monotonic()
        self.queue.put(event)

    def _encode_wire(self, raw):
        if len(raw) >= _WIRE_COMPRESS_MIN:
            packed = self._compress(raw)
            if len(packed) < len(raw):
                return struct.pack('>BI', 1, len(packed)) + packed
        return struct.pack('>BI', 0, len(raw)) + raw

    def request(self, op, **params):
        if op == 'submit':
            # What a busy bot does with it; the daemon supplies none.
            params.setdefault('delivery', 'reject')
        if op == 'create':
            # This client's choice for a new bot; the daemon supplies none.
            params.setdefault('model', 'openai/synthetic-model')
            params.setdefault('instructions', 'Test agent.')
            params.setdefault('tools', getattr(self, 'tools', ['echo']))
            if getattr(self, 'settings', None):
                params.setdefault('settings', self.settings)
        self.next_id += 1
        raw = (json.dumps(dict(id=self.next_id, op=op, **params)) + '\n').encode()
        self.socket.sendall(raw)
        return self.receive(lambda e: e.get('id') == self.next_id)

    def close(self):
        try:
            self._raw_socket.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        if self.worker is not None:
            self.worker.join(timeout=2)
        self.reader.close()
        self._raw_socket.close()


class SocketClient:
    def __init__(self, binary, path, url, tools, extra=(), settings=None, env=None):
        # Keep AF_UNIX paths short even in deep remote snapshot directories.
        self.directory = tempfile.TemporaryDirectory(prefix='agent-bench-', dir='/tmp')
        self.socket_path = Path(self.directory.name) / 'daemon.sock'
        self.followers, self.turns = {}, {}
        self.control = None
        self.process = subprocess.Popen(
            [str(binary), *serve_args(path, url, extra=extra), '--socket', str(self.socket_path)],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True, env=env or clean_env())
        try:
            deadline = time.monotonic() + 5
            while True:
                # The path appears at bind, a moment before the daemon listens.
                try:
                    self.control = Connection(self.socket_path)
                    break
                except (FileNotFoundError, ConnectionRefusedError):
                    if self.process.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError('daemon startup failed')
                    time.sleep(.01)
            self.control.tools = tools.split(',')
            self.control.settings = settings
            # What the daemon said as it started, as the stdio client keeps it.
            self.ready = self.control.ready
        except Exception:
            self.close(kill=True)
            raise

    def request(self, op, **params):
        response = self.control.request(op, **params)
        if 'result' not in response:
            return response
        if op in ('create', 'inspect') and params['bot'] not in self.followers:
            bot = params['bot']
            follower = Connection(self.socket_path)
            self.followers[bot] = follower
            assert 'result' in follower.request('follow', bot=bot, after=0)
            follower.receive(lambda e: e.get('event') == 'follow_live')
        if op == 'submit':
            self.turns[number(response['result'])] = params['bot']
        return response

    def finished(self, turn, timeout=5):
        return self.followers[self.turns[turn]].finished(turn, timeout)

    def verify_followers(self, pages):
        for bot, page in pages.items():
            assert self.followers[bot].durable == page['events'], 'follower/replay mismatch'

    def close(self, kill=False):
        try:
            if self.process.poll() is None:
                if kill or self.control is None:
                    self.process.kill()
                else:
                    self.control.request('shutdown')
                self.process.wait(timeout=5)
        finally:
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait(timeout=5)
            for follower in self.followers.values():
                follower.close()
            if self.control:
                self.control.close()
            self.directory.cleanup()
