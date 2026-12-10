#!/usr/bin/env python3
"""Deterministic, zero-spend, byte-transparent NBR wire-byte benchmark suite.

Measures EXACT raw wire bytes (`tx_bytes`, `rx_bytes`, `total_bytes`, `wall_ms`)
across Agent & Sonny's major network/IPC wires using byte-transparent relays
(`RawByteProxy` over TCP and AF_UNIX, plus a raw stdio pipe counter for
`SONNY_LINK_SSH`). All test data is generated deterministically in-memory from
a fixed seed (never reading tracked repository files).

Usage:
    .local/venv/bin/python bench/nbr_wire.py \
        --agent PATH --sonny PATH [--voice-bench-bin PATH] \
        [--only CASE1,CASE2] [--provider-request-encoding zstd] \
        --out FILE.json
"""
from __future__ import annotations

import argparse
import asyncio
import base64
from contextlib import ExitStack
import gzip
import html
import io
import json
import math
import os
from pathlib import Path
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

try:
    import zstandard as zstd  # type: ignore
except ImportError:  # pragma: no cover
    zstd = None

try:
    import brotli as _brotli  # type: ignore
except ImportError:
    try:
        import brotlicffi as _brotli  # type: ignore
    except ImportError:
        _brotli = None


REPO_ROOT = Path(__file__).resolve().parents[1]
PROXY_CHUNK = 65_536

CORE_CASES = (
    "provider_responses_http",
    "provider_anthropic_http",
    "provider_http_aux",
    "daemon_socket_stream",
    "daemon_socket_fleet",
    "sonny_link",
    "sonny_lookout",
)
VOICE_CASES = ("voice_live_ws", "voice_sonic_h2")
ALL_CASES = CORE_CASES + VOICE_CASES


def log(msg: str) -> None:
    print(f"[nbr_wire] {msg}", file=sys.stderr, flush=True)


def clean_env(**extra: str) -> dict[str, str]:
    keep = ("PATH", "LANG", "LC_ALL", "TMPDIR", "USER", "LOGNAME")
    env = {k: v for k, v in os.environ.items() if k in keep}
    env.update(extra)
    return env


def git_sha() -> str:
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--short=12", "HEAD"],
            cwd=REPO_ROOT,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        return out.strip()
    except Exception:
        return "unknown"


def _trailing_int(text: str) -> int:
    m = re.search(r"(\d+)$", text)
    return int(m.group(1)) if m else 0


def _terminate_proc(proc: subprocess.Popen, pg: bool = True) -> None:
    if proc.poll() is not None:
        return
    try:
        if pg:
            os.killpg(proc.pid, signal.SIGTERM)
        else:
            proc.terminate()
        proc.wait(timeout=3)
    except Exception:
        try:
            if pg:
                os.killpg(proc.pid, signal.SIGKILL)
            else:
                proc.kill()
        except ProcessLookupError:
            pass
        proc.wait(timeout=3)


def _case_result(tx: int, rx: int, started: float, detail: dict | None = None) -> dict:
    res: dict = {
        "tx_bytes": tx,
        "rx_bytes": rx,
        "total_bytes": tx + rx,
        "wall_ms": round((time.perf_counter() - started) * 1000.0, 2),
    }
    if detail is not None:
        res["detail"] = detail
    return res


# ---------------------------------------------------------------------------
# Byte-transparent RawByteProxy (TCP and AF_UNIX)
# ---------------------------------------------------------------------------


class RawByteProxy:
    """Byte-transparent raw chunk relay for TCP or AF_UNIX sockets.

    Never inspects, decodes, or assumes line framing; pumps raw 65536-byte
    chunks so it works identically on plaintext JSONL, compressed streams,
    HTTP/1.1, HTTP/2, WebSocket, and binary wire protocols.
    """

    def __init__(self, family: int, listen_addr, upstream_addr):
        self.family = family
        self.upstream_addr = upstream_addr
        self._lock = threading.Lock()
        self.tx_bytes = 0  # client -> upstream
        self.rx_bytes = 0  # upstream -> client
        self.connections = 0
        self._stop = threading.Event()
        self._active_socks: set[socket.socket] = set()
        self._threads: list[threading.Thread] = []

        self._server = socket.socket(family, socket.SOCK_STREAM)
        if family == socket.AF_INET:
            self._server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        elif family == socket.AF_UNIX and os.path.exists(listen_addr):
            os.unlink(listen_addr)
        self._server.bind(listen_addr)
        self._server.listen(256)
        self._server.settimeout(0.2)
        self.listen_addr = self._server.getsockname()
        self._accept_thread = threading.Thread(
            target=self._accept_loop, name="raw-proxy-accept", daemon=True
        )
        self._accept_thread.start()

    @classmethod
    def tcp(cls, upstream_port: int, upstream_host: str = "127.0.0.1") -> "RawByteProxy":
        return cls(socket.AF_INET, ("127.0.0.1", 0), (upstream_host, upstream_port))

    @classmethod
    def unix(cls, listen_path: str | Path, upstream_path: str | Path) -> "RawByteProxy":
        return cls(socket.AF_UNIX, str(listen_path), str(upstream_path))

    @property
    def port(self) -> int:
        assert self.family == socket.AF_INET
        return int(self.listen_addr[1])

    def counts(self) -> tuple[int, int]:
        with self._lock:
            return self.tx_bytes, self.rx_bytes

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                client, _ = self._server.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                upstream = socket.socket(self.family, socket.SOCK_STREAM)
                upstream.connect(self.upstream_addr)
            except OSError:
                try:
                    client.close()
                except OSError:
                    pass
                continue
            t1 = threading.Thread(target=self._pump, args=(client, upstream, True), daemon=True)
            t2 = threading.Thread(target=self._pump, args=(upstream, client, False), daemon=True)
            with self._lock:
                self.connections += 1
                self._active_socks.update((client, upstream))
                self._threads.extend((t1, t2))
            t1.start()
            t2.start()

    def _pump(self, src: socket.socket, dst: socket.socket, is_tx: bool) -> None:
        try:
            while True:
                data = src.recv(PROXY_CHUNK)
                if not data:
                    break
                with self._lock:
                    if is_tx:
                        self.tx_bytes += len(data)
                    else:
                        self.rx_bytes += len(data)
                dst.sendall(data)
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def close(self, drain_s: float = 0.05) -> tuple[int, int]:
        if drain_s > 0:
            time.sleep(drain_s)
        self._stop.set()
        try:
            self._server.close()
        except OSError:
            pass
        with self._lock:
            socks = list(self._active_socks)
            threads = list(self._threads)
        for s in socks:
            for fn in (lambda sk=s: sk.shutdown(socket.SHUT_RDWR), s.close):
                try:
                    fn()
                except OSError:
                    pass
        self._accept_thread.join(timeout=1.0)
        for t in threads:
            t.join(timeout=0.2)
        if self.family == socket.AF_UNIX and isinstance(self.listen_addr, str):
            try:
                os.unlink(self.listen_addr)
            except OSError:
                pass
        return self.counts()


# ---------------------------------------------------------------------------
# Deterministic self-contained synthetic corpus (zero repo file reads)
# ---------------------------------------------------------------------------


class _Rng:
    """Self-contained SplitMix64 PRNG (deterministic across Python versions)."""

    def __init__(self, seed: int):
        self.state = seed & 0xFFFFFFFFFFFFFFFF

    def u64(self) -> int:
        self.state = (self.state + 0x9E3779B97F4A7C15) & 0xFFFFFFFFFFFFFFFF
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & 0xFFFFFFFFFFFFFFFF
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & 0xFFFFFFFFFFFFFFFF
        return (z ^ (z >> 31)) & 0xFFFFFFFFFFFFFFFF

    def randrange(self, stop: int) -> int:
        return self.u64() % stop

    def randint(self, lo: int, hi: int) -> int:
        return lo + self.randrange(hi - lo + 1)

    def pick(self, seq):
        return seq[self.randrange(len(seq))]

    def hex_id(self, nbytes: int = 4) -> str:
        return f"{self.u64() & ((1 << (nbytes * 8)) - 1):0{nbytes * 2}x}"


_PROSE_NOUNS = (
    "scheduler buffer socket payload frame header cursor ledger pacer window "
    "channel queue pipeline codec worker daemon relay stream snapshot record "
    "manifest digest index guard lease shard handle batch chunk delta event "
    "session transcript lineage checkpoint metric budget quota slot pool probe "
    "gateway proxy router parser encoder decoder filter table offset segment "
    "envelope marker artifact catalog registry monitor timer deadline timeout "
    "retry backoff fanout throughput latency footprint memory cache journal "
    "history fork branch turn round message request response fragment summary "
    "report trace diagnostic audit client peer host server store writer reader "
    "limiter tracker barrier latch token counter gauge histogram profile"
).split()

_PROSE_VERBS = (
    "reclaims bounds amortizes preserves validates isolates coalesces tracks "
    "drains flushes rotates reconciles defers schedules normalizes indexes "
    "negotiates enforces serializes streams partitions mirrors verifies compacts "
    "evicts deduplicates throttles propagates batches anchors inspects recovers "
    "replays resolves aggregates annotates decodes encodes parses routes parks "
    "wakes trims caps splits merges queues polls emits forwards filters checks "
    "measures clamps resets refreshes prunes binds closes opens buffers aligns"
).split()

_PROSE_ADJS = (
    "bounded durable non-blocking deterministic ordered fair idempotent streaming "
    "incremental compact canonical isolated stateless resumable lossless explicit "
    "measured concurrent pipelined monotone stable lightweight transient buffered "
    "adaptive strict aligned scoped reproducible compressed indexed atomic deferred "
    "verified auditable local remote upstream downstream active idle parked live "
    "cold warm sparse dense raw framed chunked partial full stale fresh primary "
    "secondary shared private narrow wide shallow deep fast steady quiet noisy"
).split()

_PROSE_PREPS = (
    "across", "before", "after", "within", "during", "under", "without", "behind",
    "between", "alongside", "through", "beyond", "against", "around", "inside",
)

_PROSE_STARTERS = (
    "In practice,", "Specifically,", "During burst load,", "By contract,",
    "When configured,", "On reconnect,", "Under steady state,", "At flush time,",
    "After validation,", "For replay safety,", "Across peers,", "Once settled,",
    "Under backpressure,", "During catch-up,", "At startup,", "Before compaction,",
    "On partial reads,", "In single-thread mode,", "When idle,", "After recovery,",
)

_PROSE_UNITS = ("KiB", "MiB", "ms", "us", "bytes", "frames/s", "ops/turn", "slots", "req/s", "lines")
_PROSE_FLAGS = (
    "--store", "--socket", "--provider", "--after", "--limit", "--no-spawn",
    "--discover", "--encoding", "--flush-ms", "--max-frame", "--window", "--budget",
    "--concurrency", "--retry-ms", "--batch", "--cursor", "--timeout", "--seed",
)
_PROSE_ERRORS = (
    "UnexpectedEof", "FrameTooLarge", "InvalidHeader", "ChecksumMismatch",
    "PoolClosed", "QuotaExhausted", "BackoffRequired", "StaleCursor",
    "UnsupportedEncoding", "TruncatedPayload", "ProtocolViolation", "QueueFull",
    "DeadlineExceeded", "BrokenPipe", "InvalidUtf8", "SequenceGap",
    "RateLimited", "Overloaded", "DecodeOverflow", "WriteStalled",
)

_RS_VERBS = (
    "encode", "decode", "flush", "park", "wake", "route", "verify", "merge",
    "drain", "split", "compact", "reserve", "release", "classify", "negotiate",
    "append", "snapshot", "replay", "index", "prune", "throttle", "probe",
    "dispatch", "settle", "commit", "refresh", "sanitize", "parse", "trim",
    "collect", "advance", "rewind", "inspect", "resolve", "clamp", "seal",
)
_RS_TYPES = (
    "usize", "u64", "u32", "i64", "u16", "bool", "String", "Vec<u8>",
    "Option<u64>", "Option<usize>", "Option<String>", "Duration",
    "BTreeMap<String, u64>", "Vec<String>", "[u8; 8]",
)


def _ident(rng: _Rng, parts: int = 2) -> str:
    if parts == 2:
        return f"{rng.pick(_PROSE_NOUNS)}_{rng.pick(_PROSE_NOUNS)}"
    return f"{rng.pick(_RS_VERBS)}_{rng.pick(_PROSE_NOUNS)}_{rng.pick(_PROSE_NOUNS)}"


def _np(rng: _Rng) -> str:
    form = rng.randrange(4)
    if form == 0:
        return f"the {rng.pick(_PROSE_ADJS)} {rng.pick(_PROSE_NOUNS)}"
    if form == 1:
        return f"each {rng.pick(_PROSE_NOUNS)} {rng.pick(_PROSE_NOUNS)}"
    if form == 2:
        return f"{rng.pick(_PROSE_ADJS)} {rng.pick(_PROSE_NOUNS)} {rng.pick(_PROSE_NOUNS)}"
    return f"a {rng.pick(_PROSE_ADJS)} {rng.pick(_PROSE_NOUNS)}"


def _gen_sentence(rng: _Rng) -> str:
    pat = rng.randrange(9)
    n1, n2, n3 = _np(rng), _np(rng), _np(rng)
    v1, v2 = rng.pick(_PROSE_VERBS), rng.pick(_PROSE_VERBS)
    prep = rng.pick(_PROSE_PREPS)
    mod = f"{rng.pick(_PROSE_NOUNS)}::{rng.pick(_PROSE_NOUNS)}"
    num, frac, unit = rng.randint(2, 980), rng.randint(0, 99), rng.pick(_PROSE_UNITS)
    if pat == 0:
        return f"{n1[0].upper()}{n1[1:]} {v1} {n2} {prep} {n3}."
    if pat == 1:
        return f"{rng.pick(_PROSE_STARTERS)} `{mod}` {v1} {n2} within {num}.{frac:02d} {unit} {prep} {n3}."
    if pat == 2:
        return f"Unlike {n1}, {n2} {v1} {n3} up to {num} {unit} via `{rng.pick(_PROSE_FLAGS)}`."
    if pat == 3:
        return f"Measured runs (`ref={rng.hex_id(3)}`) show {n1} scaling at {num}.{frac:02d} {unit} {prep} {n2}."
    if pat == 4:
        return f"When `{rng.pick(_PROSE_ERRORS)}` fires in `{mod}`, {n1} {v1} {n2} at offset `0x{rng.hex_id(3)}`."
    if pat == 5:
        return f"Setting `{rng.pick(_PROSE_FLAGS)}={num}` keeps {n1} {rng.pick(_PROSE_ADJS)} while {n2} {v2} {n3}."
    if pat == 6:
        return f"Every pass {v1} {n1} first, then {v2} {n2} {prep} `{mod}` ({num} {unit})."
    if pat == 7:
        return f"If {n1} exceeds {num} {unit}, `{_ident(rng)}` {v1} {n2} and logs `{rng.pick(_PROSE_ERRORS)}`."
    return f"Because {n1} remains {rng.pick(_PROSE_ADJS)}, {n2} {v1} {n3} without extra {rng.pick(_PROSE_NOUNS)} copies."


def _gen_markdown(rng: _Rng, target_bytes: int, doc_title: str, doc_tag: str) -> str:
    """Generate realistic, medium-entropy technical Markdown documentation."""
    out = [f"# {doc_title}\n\n"]
    size = len(out[0])
    sec = 0
    while size < target_bytes:
        h = f"## {sec + 1}. {rng.pick(_PROSE_ADJS).title()} {rng.pick(_PROSE_NOUNS).title()} {rng.pick(_PROSE_NOUNS).title()} ({doc_tag}-{rng.hex_id(2)})\n\n"
        out.append(h)
        size += len(h)

        for _ in range(rng.randint(2, 3)):
            para = " ".join(_gen_sentence(rng) for _ in range(rng.randint(3, 5))) + "\n\n"
            out.append(para)
            size += len(para)

        extra_kind = sec % 4
        if extra_kind == 0:
            bullets = [
                f"- `{rng.pick(_RS_VERBS)}_{rng.pick(_PROSE_NOUNS)}`: {_gen_sentence(rng)}"
                for _ in range(rng.randint(3, 5))
            ]
            block = "\n".join(bullets) + "\n\n"
        elif extra_kind == 1:
            rows = ["| Metric | Module | Cap | Observed |", "| --- | --- | ---: | ---: |"]
            for _ in range(rng.randint(3, 4)):
                rows.append(
                    f"| `{_ident(rng)}` | `{rng.pick(_PROSE_NOUNS)}::{rng.pick(_PROSE_NOUNS)}` | "
                    f"{rng.randint(16, 8192)} {rng.pick(_PROSE_UNITS)} | {rng.randint(1, 999)}.{rng.randint(0, 99):02d} |"
                )
            block = "\n".join(rows) + "\n\n"
        elif extra_kind == 2:
            block = (
                "```toml\n"
                f"[{doc_tag}.{_ident(rng)}]\n"
                f"{_ident(rng)} = {rng.randint(16, 4096)}\n"
                f"{rng.pick(_PROSE_NOUNS)}_ms = {rng.randint(50, 9000)}\n"
                f"encoding = \"{rng.pick(('zstd', 'gzip', 'br', 'identity'))}\"\n"
                f"tag = \"{rng.hex_id(4)}\"\n"
                "```\n\n"
            )
        else:
            block = f"> Note ({rng.hex_id(2)}): {_gen_sentence(rng)} {_gen_sentence(rng)}\n\n"
        out.append(block)
        size += len(block)
        sec += 1
    return "".join(out)[:target_bytes]


def _gen_rust_stmt(rng: _Rng, v_in: str, v_acc: str, v_lim: str) -> str:
    kind = rng.randrange(10)
    tmp = rng.pick(_PROSE_NOUNS)
    err = rng.pick(_PROSE_ERRORS)
    k1, k2 = rng.randint(3, 251), rng.randint(16, 4096)
    if kind == 0:
        return (
            f"    if {v_in}.len() > {v_lim}.saturating_add({k2}) {{\n"
            f"        return Err(WireError::{err}({v_in}.len(), \"{tmp}:{rng.hex_id(2)}\"));\n"
            "    }"
        )
    if kind == 1:
        return (
            f"    let {tmp}_span = {v_in}.len().min({k2});\n"
            f"    {v_acc} = {v_acc}.wrapping_mul({k1}).wrapping_add({tmp}_span as u64 ^ 0x{rng.hex_id(3)});"
        )
    if kind == 2:
        return (
            f"    for ({tmp}_i, &{tmp}_b) in {v_in}.iter().take({k1}).enumerate() {{\n"
            f"        {v_acc} = {v_acc}.rotate_left({rng.randint(1, 15)}) ^ (({tmp}_b as u64) + ({tmp}_i as u64));\n"
            "    }"
        )
    if kind == 3:
        return (
            f"    let {tmp}_mask: u64 = 0x{rng.hex_id(4)};\n"
            f"    let {tmp}_aligned = ({v_acc} ^ {tmp}_mask).saturating_add({k2});\n"
            f"    {v_acc} = {tmp}_aligned & 0x{rng.hex_id(4)};"
        )
    if kind == 4:
        return (
            f"    if let Some(&{tmp}_head) = {v_in}.first() {{\n"
            f"        if ({tmp}_head as usize) == {k1 % 128} {{\n"
            f"            {v_acc} = {v_acc}.saturating_add({k2});\n"
            "        }\n"
            "    }"
        )
    if kind == 5:
        return (
            f"    let {tmp}_step = ({v_lim} / {rng.randint(2, 16)}).max({rng.randint(8, 64)});\n"
            f"    let mut {tmp}_pos = 0usize;\n"
            f"    while {tmp}_pos < {v_in}.len() {{\n"
            f"        let {tmp}_end = ({tmp}_pos + {tmp}_step).min({v_in}.len());\n"
            f"        {v_acc} ^= ({tmp}_end - {tmp}_pos) as u64;\n"
            f"        {tmp}_pos = {tmp}_end;\n"
            "    }"
        )
    if kind == 6:
        return (
            f"    let {tmp}_tag = format!(\"{rng.pick(_PROSE_NOUNS)}:{{}}:{{:x}}\", {v_in}.len(), {v_acc});\n"
            f"    {v_acc} = {v_acc}.wrapping_add({tmp}_tag.len() as u64);"
        )
    if kind == 7:
        return (
            f"    match {v_in}.len() % {rng.randint(3, 7)} {{\n"
            f"        0 => {v_acc} = {v_acc}.wrapping_add({k1}),\n"
            f"        1 => {v_acc} = {v_acc}.wrapping_sub({rng.randint(1, 31)}),\n"
            f"        _ => {v_acc} ^= 0x{rng.hex_id(3)},\n"
            "    }"
        )
    if kind == 8:
        return (
            f"    let {tmp}_budget = {v_lim}.saturating_sub({v_in}.len());\n"
            f"    if {tmp}_budget == 0 && ({v_acc} & {rng.randint(1, 15)}) == 0 {{\n"
            f"        return Err(WireError::{err}({k2}, \"budget_{tmp}\"));\n"
            "    }"
        )
    return (
        f"    let {tmp}_chunks = {v_in}.chunks({rng.randint(16, 128)}).count() as u64;\n"
        f"    {v_acc} = {v_acc}.saturating_add({tmp}_chunks * {rng.randint(3, 19)});"
    )


def _gen_rust(rng: _Rng, target_bytes: int, mod_name: str) -> str:
    """Generate realistic, medium-entropy synthetic Rust source code."""
    parts = [
        f"//! Synthetic `{mod_name}` wire-benchmark module (deterministic fixture).\n\n"
        "use std::collections::BTreeMap;\n"
        "use std::time::Duration;\n\n"
    ]
    size = len(parts[0])
    idx = 0
    while size < target_bytes:
        ty_name = f"{rng.pick(_PROSE_ADJS).replace('-', '').title()}{rng.pick(_PROSE_NOUNS).title()}{idx:02d}"
        kind = idx % 4
        if kind == 0:
            used_f: set[str] = set()
            fields = []
            for _ in range(rng.randint(4, 7)):
                fname = _ident(rng)
                if fname in used_f:
                    fname = f"{fname}_{rng.randrange(99)}"
                used_f.add(fname)
                fields.append(f"    pub {fname}: {rng.pick(_RS_TYPES)},")
            m1, m2 = f"{rng.pick(_RS_VERBS)}_{rng.pick(_PROSE_NOUNS)}", f"{rng.pick(_RS_VERBS)}_{rng.pick(_PROSE_NOUNS)}"
            if m2 == m1:
                m2 = f"{m2}_next"
            p_in, p_acc, p_lim = rng.pick(_PROSE_NOUNS), f"{rng.pick(_PROSE_NOUNS)}_acc", f"{rng.pick(_PROSE_NOUNS)}_cap"
            stmts = "\n".join(_gen_rust_stmt(rng, p_in, p_acc, p_lim) for _ in range(rng.randint(2, 4)))
            block = (
                f"/// {_gen_sentence(rng)}\n"
                "#[derive(Debug, Clone, PartialEq, Eq)]\n"
                f"pub struct {ty_name} {{\n" + "\n".join(fields) + "\n}\n\n"
                f"impl {ty_name} {{\n"
                f"    pub const LIMIT_{rng.pick(_PROSE_NOUNS).upper()}: usize = {rng.randint(256, 65536)};\n"
                f"    pub fn {m1}(&mut self, {p_in}: &[u8], {p_lim}: usize) -> Result<u64, WireError> {{\n"
                f"        let mut {p_acc}: u64 = 0x{rng.hex_id(4)};\n"
                f"{stmts}\n"
                f"        Ok({p_acc})\n"
                "    }\n"
                f"    pub fn {m2}(&self, seq: u64) -> Option<u64> {{\n"
                f"        (seq > {rng.randint(0, 7)} && seq < {rng.randint(4096, 65536)}).then_some(seq ^ 0x{rng.hex_id(3)})\n"
                "    }\n"
                "}\n\n"
            )
        elif kind == 1:
            variants = [
                (f"{rng.pick(_RS_VERBS).title()}{rng.pick(_PROSE_NOUNS).title()}{v}", rng.randint(5, 4500), rng.pick(_PROSE_UNITS))
                for v in range(rng.randint(4, 6))
            ]
            v_defs = "\n".join(f"    {v}(u64), // {u}" for v, _, u in variants)
            v_arms = "\n".join(f"            Self::{v}(n) => n.saturating_add({d})," for v, d, _ in variants)
            block = (
                f"/// {_gen_sentence(rng)}\n"
                "#[derive(Debug, Clone, Copy, PartialEq, Eq)]\n"
                f"pub enum {ty_name} {{\n{v_defs}\n}}\n\n"
                f"impl {ty_name} {{\n"
                f"    pub fn {rng.pick(_RS_VERBS)}_delay_ms(self) -> u64 {{\n"
                f"        match self {{\n{v_arms}\n        }}\n"
                "    }\n"
                "}\n\n"
            )
        elif kind == 2:
            fn_name = f"{_ident(rng, 3)}_{idx}"
            p_in, p_acc, p_lim = rng.pick(_PROSE_NOUNS), f"{rng.pick(_PROSE_NOUNS)}_sum", f"{rng.pick(_PROSE_NOUNS)}_max"
            stmts = "\n".join(_gen_rust_stmt(rng, p_in, p_acc, p_lim) for _ in range(rng.randint(3, 5)))
            block = (
                f"/// {_gen_sentence(rng)}\n"
                f"pub fn {fn_name}({p_in}: &[u8], {p_lim}: usize) -> Result<u64, WireError> {{\n"
                f"    let mut {p_acc}: u64 = 0x{rng.hex_id(4)};\n"
                f"{stmts}\n"
                f"    Ok({p_acc})\n"
                "}\n\n"
            )
        else:
            tname = f"test_{rng.pick(_RS_VERBS)}_{rng.pick(_PROSE_NOUNS)}_{idx}"
            v_a, v_b = rng.randint(64, 4096), rng.randint(1, 255)
            block = (
                "#[test]\n"
                f"fn {tname}() {{\n"
                f"    // {_gen_sentence(rng)}\n"
                f"    let raw = b\"{mod_name}/{_ident(rng)}:{rng.hex_id(4)}:{v_a}\";\n"
                f"    let mut out = Vec::with_capacity({v_a});\n"
                "    out.extend_from_slice(raw);\n"
                f"    assert!(out.len() <= raw.len() + ({v_b} & 0x0f));\n"
                "}\n\n"
            )
        parts.append(block)
        size += len(block)
        idx += 1
    return "".join(parts)[:target_bytes]


def _png_chunk(tag: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(payload, zlib.crc32(tag)) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)


def generate_realistic_png(width: int, height: int, seed: int = 1337, grain: int = 22) -> bytes:
    """Generate a deterministic, non-trivial RGB PNG (UI dashboard + chart + glyph bands).

    Pure stdlib (`zlib` + `struct`), decodable by Rust's `image` crate.
    """
    curve_a = [
        int(height * 0.62 - height * 0.18 * math.sin(x * 0.045 + seed) - height * 0.08 * math.cos(x * 0.11))
        for x in range(width)
    ]
    curve_b = [
        int(height * 0.70 - height * 0.12 * math.cos(x * 0.032 + seed * 0.5) - height * 0.05 * math.sin(x * 0.17))
        for x in range(width)
    ]
    pad = max(8, width // 32)
    header_h = max(18, height // 10)
    split_x = width // 2
    left_end = split_x - pad // 2
    right_start = split_x + pad // 2
    right_end = width - pad
    panel_top = header_h + pad
    panel_bot = height - pad

    noise_len = 4099
    noise_tbl = [0] * noise_len
    st = (seed * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
    span = 2 * grain + 1
    for i in range(noise_len):
        st = (st * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
        noise_tbl[i] = int((st >> 56) % span) - grain

    right_w = max(1, right_end - right_start)
    bar_tops = [
        panel_bot - 12 - (((rx // 14) * 29 + seed) % max(16, height // 3))
        if (rx % 14) in (2, 3, 4, 5, 6, 7, 8, 9)
        else height + 1
        for rx in range(right_w)
    ]

    row_stride = 1 + width * 3
    rows = bytearray(row_stride * height)
    w_den = max(1, width - 1)
    h_den = max(1, height - 1)

    for y in range(height):
        base_out = y * row_stride
        rows[base_out] = 0
        gy_r, gy_g, gy_b = (18 * y) // h_den, (26 * y) // h_den, (32 * y) // h_den
        in_panel_y = panel_top <= y < panel_bot
        is_panel_border_y = y == panel_top or y == panel_bot - 1
        ly = y - panel_top - 6
        line_no = ly // 10 if ly >= 0 else -1
        row_in_line = ly % 10 if ly >= 0 else 9
        line_len = 36 + ((line_no * 37 + seed) % max(20, left_end - pad - 48)) if line_no >= 0 else 0
        grid_y = (y % 24) == 0
        noise_off = (y * 173 + seed) % noise_len

        for x in range(width):
            if y < header_h:
                if y == header_h - 1:
                    r, g, b = 74, 138, 224
                elif 6 <= y < header_h - 6 and pad <= x < width // 3 and (x % 6) < 4 and (((x * 7 + y * 13 + seed) ^ (x >> 2)) & 3) != 0:
                    r, g, b = 216, 226, 242
                else:
                    r, g, b = 26, 33, 52
            elif in_panel_y and pad <= x < left_end:
                if is_panel_border_y or x == pad or x == left_end - 1:
                    r, g, b = 72, 86, 114
                else:
                    lx = x - pad - 6
                    if row_in_line < 6 and 0 <= lx < line_len and (lx % 5) < 4:
                        ch = lx // 5
                        hv = ((line_no * 131 + ch * 17 + row_in_line * 31 + seed) * 2654435761) & 0xFFFFFFFF
                        if (hv >> 30) != 0:
                            r, g, b = (132, 186, 248) if ch < 5 else ((152, 224, 168) if (line_no & 3) == 0 else (212, 218, 232))
                        else:
                            r, g, b = 32, 39, 54
                    else:
                        r, g, b = 32, 39, 54
            elif in_panel_y and right_start <= x < right_end:
                if is_panel_border_y or x == right_start or x == right_end - 1:
                    r, g, b = 72, 86, 114
                else:
                    rx = x - right_start
                    if abs(y - curve_a[x]) <= 1:
                        r, g, b = 246, 178, 72
                    elif abs(y - curve_b[x]) <= 1:
                        r, g, b = 92, 214, 162
                    elif y >= bar_tops[rx]:
                        bi = rx // 14
                        r, g, b = 56 + (bi * 17) % 80, 128 + (bi * 13) % 70, 198
                    elif grid_y or (x % 24) == 0:
                        r, g, b = 42, 50, 68
                    else:
                        r, g, b = 28, 34, 48
            else:
                r = 20 + (28 * x) // w_den + gy_r
                g = 28 + (34 * (w_den - x)) // w_den + gy_g
                b = 46 + (44 * x) // w_den + gy_b

            if grain > 0 and ((x + y) % 2 == 0 or (x > split_x and y > height // 2)):
                d = noise_tbl[(noise_off + x * 13) % noise_len]
                r = max(0, min(255, r + d))
                g = max(0, min(255, g + (d >> 1)))
                b = max(0, min(255, b - (d >> 1)))

            p = base_out + 1 + x * 3
            rows[p], rows[p + 1], rows[p + 2] = r, g, b

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(bytes(rows), level=6)
    return b"\x89PNG\r\n\x1a\n" + _png_chunk(b"IHDR", ihdr) + _png_chunk(b"IDAT", idat) + _png_chunk(b"IEND", b"")


class Corpus:
    """100% self-contained deterministic synthetic corpus (code, Markdown, JSON, HTML, PNG).

    Never reads any tracked repository file from disk so repo edits cannot shift
    benchmark inputs or create fake byte deltas.
    """

    def __init__(self, seed: int = 0x4E42525F57495245):
        self._seed = seed
        self.readme = _gen_markdown(_Rng(seed ^ 0x101), 12_000, "Runtime Overview", "overview")
        self.agents = _gen_markdown(_Rng(seed ^ 0x202), 10_000, "Engineering Invariants", "invariants")
        self.next_md = _gen_markdown(_Rng(seed ^ 0x303), 28_000, "Wire Performance Notes", "perf")
        self.provider_rs = _gen_rust(_Rng(seed ^ 0x404), 8_000, "provider")
        self.codec_rs = _gen_rust(_Rng(seed ^ 0x505), 8_000, "codec")

        self.instructions = (
            self._line_slice(self.agents, 0, 1400)
            + "\n\n"
            + self._line_slice(self.readme, 0, 1100)
        )
        self.workspace_files: dict[str, str] = {
            "provider_slice.rs": self._line_slice(self.provider_rs, 0, 4096),
            "codec_slice.rs": self._line_slice(self.codec_rs, 0, 4096),
            "readme_slice.md": self._line_slice(self.readme, 0, 4096),
            "agents_slice.md": self._line_slice(self.agents, 0, 4096),
        }
        self._prose_pool = self.next_md + "\n" + self.readme + "\n" + self.agents
        self._cache: dict[str, bytes] = {}

    def _cached(self, key: str, builder) -> bytes:
        if key not in self._cache:
            self._cache[key] = builder()
        return self._cache[key]

    @property
    def workspace_png(self) -> bytes:
        return self._cached("workspace_png", lambda: generate_realistic_png(480, 360, seed=2026, grain=22))

    @property
    def link_png(self) -> bytes:
        return self._cached("link_png", lambda: generate_realistic_png(560, 420, seed=4242, grain=26))

    @property
    def link_code_json(self) -> bytes:
        return self._cached("link_code_json", lambda: self._build_link_code_json(256 * 1024))

    @property
    def models_catalog_bytes(self) -> bytes:
        return self._cached("models_catalog_bytes", lambda: self._build_models_catalog(250 * 1024))

    @property
    def web_fetch_html_bytes(self) -> bytes:
        return self._cached("web_fetch_html_bytes", lambda: self._build_html_page(150 * 1024))

    @staticmethod
    def _line_slice(text: str, start: int, length: int) -> str:
        chunk = text[start : start + length]
        if "\n" in chunk:
            chunk = chunk.rsplit("\n", 1)[0] + "\n"
        return chunk

    def text_deltas(self, bot_idx: int, turn_idx: int, count: int = 30) -> list[str]:
        pool = self._prose_pool
        stride = 84
        base = (bot_idx * 1733 + turn_idx * 911) % max(1, len(pool) - count * stride - 16)
        return [pool[base + i * stride : base + (i + 1) * stride] for i in range(count)]

    def realistic_note(self, bot_name: str, turn_idx: int, size: int = 1200) -> str:
        pool = self._prose_pool
        off = (sum(ord(c) for c in bot_name) * 197 + turn_idx * 431) % max(1, len(pool) - size - 64)
        return f"# Review Notes ({bot_name} turn {turn_idx})\n\n{self._line_slice(pool, off, size)}\n"

    def realistic_arg_text(self, index: int, size: int = 920) -> str:
        """Deterministic ~1 KiB single-line prose (safe for shell/JSON args)."""
        pool = self._prose_pool
        off = (index * 547) % max(1, len(pool) - size - 128)
        cleaned = re.sub(r"\s+", " ", re.sub(r"[^A-Za-z0-9 .,;:_/+=-]+", " ", pool[off : off + size + 128])).strip()
        return cleaned[:size]

    def _build_link_code_json(self, target_bytes: int) -> bytes:
        specs = (
            ("synth/provider.rs", "provider", True),
            ("synth/server.rs", "server", True),
            ("synth/codec.rs", "codec", True),
            ("synth/fetch.rs", "fetch", True),
            ("synth/perf_notes.md", "perf", False),
            ("synth/overview.md", "overview", False),
            ("synth/invariants.md", "invariants", False),
        )
        entries = []
        total, idx = 64, 0
        while total < target_bytes:
            name, tag, is_rs = specs[idx % len(specs)]
            rng = _Rng(self._seed ^ 0xA000 ^ (idx * 0x9E37))
            raw = _gen_rust(rng, 4200, f"{tag}_{idx}") if is_rs else _gen_markdown(rng, 4200, f"Design Notes {idx}", f"{tag}{idx}")
            snippet = self._line_slice(raw, 0, 4096)
            entry = {
                "path": f"rev_{idx // len(specs)}/{name}",
                "lines": snippet.count("\n"),
                "sha_hint": f"{(idx * 2654435761) & 0xFFFFFFFF:08x}",
                "content": snippet,
            }
            entries.append(entry)
            total += len(json.dumps(entry, separators=(",", ":")).encode("utf-8")) + 1
            idx += 1
        return json.dumps(
            {"schema": "nbr_bundle_v1", "count": len(entries), "files": entries},
            separators=(",", ":"),
        ).encode("utf-8")

    def _build_models_catalog(self, target_bytes: int) -> bytes:
        vendors = ("openai", "anthropic", "google", "meta", "mistral", "deepseek", "qwen", "cohere")
        families = ("pro", "flash", "sonnet", "opus", "mini", "coder", "reasoner", "vision")
        rng = _Rng(self._seed ^ 0xC000)
        models = []
        total, idx = 64, 0
        while total < target_bytes:
            vendor = vendors[idx % len(vendors)]
            family = families[(idx // len(vendors)) % len(families)]
            rev = 202501 + (idx % 24)
            desc = f"{_gen_sentence(rng)} {_gen_sentence(rng)}"[:240]
            entry = {
                "id": f"{vendor}/{family}-{idx:03d}-{rev}",
                "object": "model",
                "name": f"{vendor.title()} {family.title()} {idx:03d}",
                "created": 1735689600 + idx * 86400,
                "owned_by": vendor,
                "context_length": 128_000 if idx % 3 else 200_000,
                "max_output_tokens": 16_384 if idx % 2 else 32_768,
                "description": desc,
                "service_tiers": ["default", "priority"] if idx % 4 == 0 else ["default"],
                "architecture": {"modality": "text+image->text", "tokenizer": f"{vendor}-tiktoken-v2"},
                "pricing": {
                    "prompt": f"{0.000001 * (1 + idx % 9):.6f}",
                    "completion": f"{0.000004 * (1 + idx % 9):.6f}",
                },
                "supported_parameters": ["temperature", "top_p", "max_tokens", "tools", "tool_choice", "reasoning"],
            }
            models.append(entry)
            total += len(json.dumps(entry, separators=(",", ":")).encode("utf-8")) + 1
            idx += 1
        return json.dumps({"object": "list", "data": models}, separators=(",", ":")).encode("utf-8")

    def _build_html_page(self, target_bytes: int) -> bytes:
        specs = (
            ("Runtime Overview", "overview", False),
            ("Engineering Invariants", "invariants", False),
            ("Wire Performance Notes", "perf", False),
            ("Provider Runtime Excerpt", "provider", True),
            ("Wire Codec Excerpt", "codec", True),
        )
        parts = [
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n"
            "<title>Runtime Architecture &amp; Wire Protocol Reference</title>\n"
            "<style>body{font-family:system-ui,sans-serif;max-width:960px;margin:2rem auto;line-height:1.5}"
            "pre{background:#111827;color:#e5e7eb;padding:1rem;border-radius:6px;overflow-x:auto}"
            "table{border-collapse:collapse;width:100%}td,th{border:1px solid #d1d5db;padding:6px 10px}</style>\n"
            "</head>\n<body>\n<header><nav><ul>"
            "<li><a href=\"/docs/architecture.html#overview\">Overview</a></li>"
            "<li><a href=\"/docs/architecture.html#provider\">Provider Loop</a></li>"
            "<li><a href=\"/docs/architecture.html#socket\">Socket Protocol</a></li>"
            "</ul></nav></header>\n<main>\n"
        ]
        size = len(parts[0].encode("utf-8"))
        sec_idx = 0
        while size < target_bytes:
            title, tag, is_code = specs[sec_idx % len(specs)]
            rng = _Rng(self._seed ^ 0xB000 ^ (sec_idx * 0x517C))
            raw = _gen_rust(rng, 3200, f"{tag}_{sec_idx}") if is_code else _gen_markdown(rng, 3200, title, f"{tag}{sec_idx}")
            chunk = self._line_slice(raw, 0, 3000)
            if is_code:
                block = (
                    f"<section id=\"sec-{sec_idx}\"><h2>{title} (Part {sec_idx + 1})</h2>\n"
                    f"<pre><code class=\"language-rust\">{html.escape(chunk)}</code></pre>\n</section>\n"
                )
            else:
                paras = [p.strip() for p in chunk.split("\n\n") if p.strip()][:8]
                body_html = "\n".join(f"<p>{html.escape(p)}</p>" for p in paras)
                block = (
                    f"<section id=\"sec-{sec_idx}\"><h2>{title} (Section {sec_idx + 1})</h2>\n"
                    f"{body_html}\n"
                    "<table><thead><tr><th>Metric</th><th>Section</th><th>Notes</th></tr></thead>"
                    f"<tbody><tr><td>wire_overhead</td><td>sec-{sec_idx}</td>"
                    "<td>Measured via byte-transparent proxy</td></tr></tbody></table>\n</section>\n"
                )
            parts.append(block)
            size += len(block.encode("utf-8"))
            sec_idx += 1
        parts.append("</main>\n<footer><p>Deterministic NBR benchmark fixture.</p></footer>\n</body>\n</html>\n")
        return "".join(parts).encode("utf-8")


# ---------------------------------------------------------------------------
# Compression helpers for mock HTTP server (supports zstd, gzip, br)
# ---------------------------------------------------------------------------


def choose_encoding(accept_encoding: str) -> str:
    """Select best supported encoding from an HTTP Accept-Encoding header."""
    if not accept_encoding:
        return "identity"
    offered: dict[str, float] = {}
    for item in accept_encoding.split(","):
        parts = [p.strip() for p in item.strip().split(";") if p.strip()]
        if not parts:
            continue
        enc, q = parts[0].lower(), 1.0
        for param in parts[1:]:
            if param.startswith("q="):
                try:
                    q = float(param[2:])
                except ValueError:
                    q = 0.0
        if q > 0.0:
            offered[enc] = max(offered.get(enc, 0.0), q)
    candidates = []
    if zstd is not None and "zstd" in offered:
        candidates.append((offered["zstd"], 3, "zstd"))
    if "gzip" in offered:
        candidates.append((offered["gzip"], 2, "gzip"))
    if _brotli is not None and "br" in offered:
        candidates.append((offered["br"], 1, "br"))
    return sorted(candidates, reverse=True)[0][2] if candidates else "identity"


def decompress_body(body: bytes, content_encoding: str) -> bytes:
    enc = content_encoding.strip().lower()
    if not enc or enc == "identity":
        return body
    if enc == "gzip":
        return gzip.decompress(body)
    if enc == "zstd":
        if zstd is None:
            raise RuntimeError("received Content-Encoding: zstd but zstandard is not installed")
        return zstd.ZstdDecompressor().stream_reader(io.BytesIO(body)).read()
    if enc == "deflate":
        return zlib.decompress(body)
    if enc == "br" and _brotli is not None:
        return _brotli.decompress(body)
    raise ValueError(f"unsupported Content-Encoding: {content_encoding!r}")


def compress_full(data: bytes, encoding: str) -> bytes:
    if encoding == "identity":
        return data
    if encoding == "gzip":
        return gzip.compress(data, compresslevel=6)
    if encoding == "zstd":
        assert zstd is not None
        return zstd.ZstdCompressor(level=3).compress(data)
    if encoding == "br":
        assert _brotli is not None
        return _brotli.compress(data)
    raise ValueError(f"unsupported encoding: {encoding}")


class StreamCompressor:
    """Per-SSE-event flushing compressor for gzip / zstd / br / identity."""

    def __init__(self, encoding: str):
        self.encoding = encoding
        if encoding == "gzip":
            self._comp = zlib.compressobj(level=6, method=zlib.DEFLATED, wbits=16 + zlib.MAX_WBITS)
        elif encoding == "zstd":
            assert zstd is not None
            self._comp = zstd.ZstdCompressor(level=3).compressobj()
        elif encoding == "br":
            assert _brotli is not None
            self._comp = _brotli.Compressor()
        else:
            self._comp = None

    def push_and_flush(self, frame: bytes) -> bytes:
        if self.encoding == "gzip":
            return self._comp.compress(frame) + self._comp.flush(zlib.Z_SYNC_FLUSH)
        if self.encoding == "zstd":
            return self._comp.compress(frame) + self._comp.flush(zstd.COMPRESSOBJ_FLUSH_BLOCK)
        if self.encoding == "br":
            return self._comp.process(frame) + self._comp.flush()
        return frame

    def finish(self) -> bytes:
        if self.encoding == "gzip":
            return self._comp.flush(zlib.Z_FINISH)
        if self.encoding == "zstd":
            return self._comp.flush(zstd.COMPRESSOBJ_FLUSH_FINISH)
        if self.encoding == "br":
            return self._comp.finish()
        return b""


# ---------------------------------------------------------------------------
# Built-in Mock HTTP/1.1 Server (Responses, Anthropic, /v1/models, web_fetch)
# ---------------------------------------------------------------------------


def _extract_responses_turn_info(req: dict) -> tuple[str, int, list[dict]]:
    """Return (bot_tag, turn_idx, tool_outputs_since_last_user_msg)."""
    items = req.get("input") or []
    last_user_idx, last_user_text = -1, ""
    for i, item in enumerate(items):
        if item.get("role") != "user":
            continue
        content = item.get("content", "")
        if isinstance(content, str):
            text = content
        elif isinstance(content, list):
            text = "".join(p.get("text", "") for p in content if isinstance(p, dict))
        else:
            text = ""
        if any(tag in text for tag in ("[NBR ", "[LOOKOUT_", "[FLEET ", "[WEBFETCH ")) or last_user_idx == -1:
            last_user_idx, last_user_text = i, text
    tool_outputs = [it for it in items[last_user_idx + 1 :] if it.get("type") == "function_call_output"]
    m = re.search(r"\[(?:NBR|FLEET|WEBFETCH)\s+bot=(\S+)\s+turn=(\d+)\]", last_user_text)
    return (m.group(1), int(m.group(2)), tool_outputs) if m else (last_user_text, 0, tool_outputs)


def _extract_anthropic_turn_info(req: dict) -> tuple[str, int, list[dict]]:
    """Return (bot_tag, turn_idx, tool_results_since_last_user_prompt)."""
    messages = req.get("messages") or []
    last_prompt_idx, last_prompt_text = -1, ""
    for i, msg in enumerate(messages):
        if msg.get("role") != "user":
            continue
        content = msg.get("content", "")
        if isinstance(content, str):
            text = content
        elif isinstance(content, list):
            text = "".join(b.get("text", "") for b in content if isinstance(b, dict) and b.get("type") == "text")
        else:
            text = ""
        if "[NBR " in text:
            last_prompt_idx, last_prompt_text = i, text
    tool_results = [
        block
        for msg in messages[last_prompt_idx + 1 :]
        if msg.get("role") == "user" and isinstance(msg.get("content"), list)
        for block in msg["content"]
        if isinstance(block, dict) and block.get("type") == "tool_result"
    ]
    m = re.search(r"\[NBR\s+bot=(\S+)\s+turn=(\d+)\]", last_prompt_text)
    return (m.group(1), int(m.group(2)), tool_results) if m else (last_prompt_text, 0, tool_results)


def _responses_envelope(resp_id: str, model: str, status: str, output: list[dict], in_tok: int, out_tok: int) -> dict:
    return {
        "id": resp_id,
        "object": "response",
        "created_at": 1735689600,
        "model": model,
        "status": status,
        "output": output,
        "error": None,
        "incomplete_details": None,
        "usage": {
            "input_tokens": in_tok,
            "output_tokens": out_tok,
            "total_tokens": in_tok + out_tok,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0},
        },
    }


def _anthropic_start(msg_id: str, model: str, in_tok: int) -> tuple[str, dict]:
    return (
        "message_start",
        {
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": None,
                "stop_sequence": None,
                "usage": {"input_tokens": in_tok, "output_tokens": 1},
            },
        },
    )


class MockHttpServer:
    """Async HTTP/1.1 mock provider + aux server running in a background thread."""

    def __init__(self, corpus: Corpus, mode: str = "workload", fetch_url: str = ""):
        self.corpus = corpus
        self.mode = mode
        self.fetch_url = fetch_url
        self.port = 0
        self.request_count = 0
        self.encodings_seen: dict[str, int] = {}
        self._ready = threading.Event()
        self._stop_loop: asyncio.Event | None = None
        self._loop: asyncio.AbstractEventLoop | None = None
        self._thread = threading.Thread(target=lambda: asyncio.run(self._serve()), name=f"mock-http-{mode}", daemon=True)
        self._thread.start()
        if not self._ready.wait(timeout=10):
            raise RuntimeError("MockHttpServer failed to start")

    async def _serve(self) -> None:
        self._loop = asyncio.get_running_loop()
        self._stop_loop = asyncio.Event()
        server = await asyncio.start_server(self._handle_conn, "127.0.0.1", 0, backlog=1024, limit=16 * 1024 * 1024)
        self.port = server.sockets[0].getsockname()[1]
        self._ready.set()
        try:
            await self._stop_loop.wait()
        finally:
            server.close()
            await server.wait_closed()

    def close(self) -> None:
        if self._loop and self._stop_loop:
            self._loop.call_soon_threadsafe(self._stop_loop.set)
        self._thread.join(timeout=3.0)

    async def _read_request(self, reader: asyncio.StreamReader):
        try:
            raw = await reader.readuntil(b"\r\n\r\n")
        except (asyncio.IncompleteReadError, ConnectionError):
            return None
        lines = raw.decode("latin1").split("\r\n")
        parts = lines[0].split(" ", 2)
        if len(parts) < 2:
            return None
        method, path = parts[0], parts[1]
        headers = {k.strip().lower(): v.strip() for line in lines[1:] if ":" in line for k, v in (line.split(":", 1),)}
        if headers.get("transfer-encoding", "").lower() == "chunked":
            chunks = bytearray()
            while True:
                size_line = await reader.readline()
                if not size_line:
                    raise asyncio.IncompleteReadError(bytes(chunks), None)
                chunk_len = int(size_line.split(b";", 1)[0].strip(), 16)
                if chunk_len == 0:
                    await reader.readline()
                    break
                chunks.extend(await reader.readexactly(chunk_len))
                await reader.readexactly(2)
            body = bytes(chunks)
        else:
            cl = int(headers.get("content-length", "0"))
            body = await reader.readexactly(cl) if cl > 0 else b""
        return method, path, headers, body

    async def _handle_conn(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while True:
                parsed = await self._read_request(reader)
                if parsed is None:
                    return
                method, path, headers, raw_body = parsed
                self.request_count += 1
                ce = headers.get("content-encoding", "identity").lower()
                self.encodings_seen[f"req:{ce}"] = self.encodings_seen.get(f"req:{ce}", 0) + 1
                body = decompress_body(raw_body, ce) if raw_body else b""
                resp_enc = choose_encoding(headers.get("accept-encoding", ""))
                self.encodings_seen[f"resp:{resp_enc}"] = self.encodings_seen.get(f"resp:{resp_enc}", 0) + 1

                clean_path = path.split("?", 1)[0]
                if method == "HEAD" and clean_path == "/api/hello":
                    writer.write(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    await writer.drain()
                elif method == "GET" and clean_path == "/v1/models":
                    await self._send_static(writer, self.corpus.models_catalog_bytes, "application/json", resp_enc)
                elif method == "GET" and clean_path == "/docs/architecture.html":
                    await self._send_static(writer, self.corpus.web_fetch_html_bytes, "text/html; charset=utf-8", resp_enc)
                elif method == "POST" and clean_path == "/v1/responses":
                    await self._send_responses_sse(writer, json.loads(body), resp_enc)
                elif method == "POST" and clean_path == "/v1/messages":
                    await self._send_anthropic_sse(writer, json.loads(body), resp_enc)
                else:
                    writer.write(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    await writer.drain()

                if headers.get("connection", "").lower() == "close":
                    return
        except (ConnectionError, asyncio.IncompleteReadError, ValueError, RuntimeError):
            pass
        finally:
            writer.close()

    async def _send_static(self, writer: asyncio.StreamWriter, payload: bytes, content_type: str, encoding: str) -> None:
        wire = compress_full(payload, encoding)
        hdrs = ["HTTP/1.1 200 OK", f"Content-Type: {content_type}", f"Content-Length: {len(wire)}"]
        if encoding != "identity":
            hdrs.append(f"Content-Encoding: {encoding}")
        hdrs.append("Connection: keep-alive")
        writer.write(("\r\n".join(hdrs) + "\r\n\r\n").encode("ascii") + wire)
        await writer.drain()

    async def _stream_sse(self, writer: asyncio.StreamWriter, events: list[tuple[str | None, dict]], encoding: str) -> None:
        hdrs = [
            "HTTP/1.1 200 OK",
            "Content-Type: text/event-stream",
            "Cache-Control: no-cache",
            "Transfer-Encoding: chunked",
            "Connection: keep-alive",
        ]
        if encoding != "identity":
            hdrs.append(f"Content-Encoding: {encoding}")
        writer.write(("\r\n".join(hdrs) + "\r\n\r\n").encode("ascii"))
        comp = StreamCompressor(encoding)
        for ev_name, payload in events:
            prefix = f"event: {ev_name}\n" if ev_name else ""
            raw = (prefix + "data: " + json.dumps(payload, separators=(",", ":")) + "\n\n").encode("utf-8")
            chunk = comp.push_and_flush(raw)
            if chunk:
                writer.write(f"{len(chunk):x}\r\n".encode("ascii") + chunk + b"\r\n")
                await writer.drain()
        tail = comp.finish()
        if tail:
            writer.write(f"{len(tail):x}\r\n".encode("ascii") + tail + b"\r\n")
        writer.write(b"0\r\n\r\n")
        await writer.drain()

    def _plan_tool_calls(self, bot: str, turn: int, round_idx: int) -> list[tuple[str, str, dict]]:
        """Deterministic realistic tool calls for workload mode (2 rounds per turn)."""
        files = list(self.corpus.workspace_files.keys())
        file_name = files[(_trailing_int(bot) + turn) % len(files)]
        if round_idx == 0:
            second = (
                (f"call_{bot}_t{turn}_r0_png", "read", {"path": "dashboard.png"})
                if turn % 2 == 0
                else (f"call_{bot}_t{turn}_r0_sh", "shell", {"command": f"wc -l {file_name} && head -n 12 {file_name}"})
            )
            return [(f"call_{bot}_t{turn}_r0_read", "read", {"path": file_name}), second]
        if round_idx == 1:
            return [
                (f"call_{bot}_t{turn}_r1_write", "write", {"path": f"notes_{bot}_t{turn}.md", "content": self.corpus.realistic_note(bot, turn, size=1150)}),
                (f"call_{bot}_t{turn}_r1_edit", "edit", {"path": f"scratch_{bot}.md", "old": f"MARKER_{bot}_TURN_{turn}", "new": f"VERIFIED_{bot}_TURN_{turn}: checked {file_name}"}),
            ]
        return []

    async def _send_responses_sse(self, writer: asyncio.StreamWriter, req: dict, encoding: str) -> None:
        model = req.get("model", "bench-model")
        bot, turn, tool_outputs = _extract_responses_turn_info(req)
        out_ids = {o.get("call_id", "") for o in tool_outputs}

        if self.mode == "web_fetch":
            events = (
                self._responses_tool_events(model, bot, turn, 0, [(f"wf_call_{turn}", "web_fetch", {"url": self.fetch_url})])
                if not tool_outputs
                else self._responses_text_events(model, bot, turn, ["Fetched architecture reference page. ", "Verified HTML-to-Markdown conversion and links."])
            )
        elif self.mode == "fleet":
            bot_num = _trailing_int(bot)
            if not tool_outputs:
                files = list(self.corpus.workspace_files.keys())
                fname = files[(bot_num + turn) % len(files)]
                calls = [
                    (f"fl_{bot}_t{turn}_r", "read", {"path": fname}),
                    (f"fl_{bot}_t{turn}_w", "write", {"path": f"fleet_{bot}_t{turn}.md", "content": self.corpus.realistic_note(bot, turn, size=700)}),
                ]
                events = self._responses_tool_events(model, bot, turn, 0, calls)
            else:
                events = self._responses_text_events(model, bot, turn, self.corpus.text_deltas(bot_num, turn, count=8))
        elif self.mode == "lookout":
            events = self._responses_lookout_events(model, bot, tool_outputs, out_ids)
        else:
            bot_num = _trailing_int(bot)
            if not tool_outputs:
                events = self._responses_tool_events(model, bot, turn, 0, self._plan_tool_calls(bot, turn, 0))
            elif not any("_r1_" in cid for cid in out_ids):
                events = self._responses_tool_events(model, bot, turn, 1, self._plan_tool_calls(bot, turn, 1))
            else:
                events = self._responses_text_events(model, bot, turn, self.corpus.text_deltas(bot_num, turn, count=30))
        await self._stream_sse(writer, events, encoding)

    def _responses_lookout_events(
        self, model: str, last_user: str, tool_outputs: list[dict], out_ids: set[str]
    ) -> list[tuple[str | None, dict]]:
        m = re.search(r"\[LOOKOUT_(TASK|UNHEARD)\s+bot=(\S+)\s+round=(\d+)\]", last_user)
        if not m:
            return self._responses_text_events(model, "lead", 0, ["Acknowledged task update; tracking progress."])
        kind, bot, rnd = m.group(1), m.group(2), int(m.group(3))
        idx = sum(ord(c) for c in bot) + rnd * 31
        arg_text = self.corpus.realistic_arg_text(idx, size=920)
        files = list(self.corpus.workspace_files.keys())
        fname = files[idx % len(files)]

        if not tool_outputs:
            calls = [
                (f"lk_{bot}_r{rnd}_sh", "shell", {"command": f"true '{arg_text}'"}),
                (f"lk_{bot}_r{rnd}_rd", "read", {"path": fname}),
                (f"lk_{bot}_r{rnd}_wr", "write", {"path": f"lk_{bot}_r{rnd}.txt", "content": self.corpus.realistic_note(bot, rnd, size=960)}),
            ]
            return self._responses_tool_events(model, bot, rnd, 0, calls)

        if kind == "TASK" and not any("_sig" in cid for cid in out_ids):
            if (_trailing_int(bot) + rnd) % 2 == 0:
                calls = [(
                    f"lk_{bot}_r{rnd}_sig",
                    "ask",
                    {
                        "question": f"Approve wire framing update for {bot} round {rnd}?",
                        "options": [{"label": "Ship with zstd default"}, {"label": "Keep gzip fallback first"}],
                        "recommended": 0,
                    },
                )]
            else:
                calls = [(
                    f"lk_{bot}_r{rnd}_sig",
                    "margin",
                    {"id": f"status-r{rnd}", "text": f"Completed round {rnd} checks on {fname}: {arg_text[:220]}"},
                )]
            return self._responses_tool_events(model, bot, rnd, 1, calls)

        return self._responses_text_events(
            model, bot, rnd, [f"Round {rnd} finished for {bot}: ", f"inspected {fname} and updated artifacts."]
        )

    @staticmethod
    def _responses_tool_events(
        model: str, bot: str, turn: int, round_idx: int, calls: list[tuple[str, str, dict]]
    ) -> list[tuple[str | None, dict]]:
        resp_id = f"resp_{bot}_t{turn}_r{round_idx}"
        events: list[tuple[str | None, dict]] = []

        def add(kind: str, **fields) -> None:
            events.append((kind, {"type": kind, "sequence_number": len(events), **fields}))

        add("response.created", response=_responses_envelope(resp_id, model, "in_progress", [], 640, 120))
        final_items = []
        for out_idx, (call_id, name, args) in enumerate(calls):
            item_id = f"fc_{call_id}"
            args_str = json.dumps(args, separators=(",", ":"))
            in_prog = {"id": item_id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": ""}
            add("response.output_item.added", output_index=out_idx, item=in_prog)
            step = max(48, len(args_str) // 3)
            for pos in range(0, len(args_str), step):
                add("response.function_call_arguments.delta", item_id=item_id, output_index=out_idx, delta=args_str[pos : pos + step])
            add("response.function_call_arguments.done", item_id=item_id, output_index=out_idx, arguments=args_str)
            done_item = {**in_prog, "status": "completed", "arguments": args_str}
            add("response.output_item.done", output_index=out_idx, item=done_item)
            final_items.append(done_item)
        add("response.completed", response=_responses_envelope(resp_id, model, "completed", final_items, 640, 120))
        return events

    @staticmethod
    def _responses_text_events(model: str, bot: str, turn: int, deltas: list[str]) -> list[tuple[str | None, dict]]:
        resp_id = f"resp_{bot}_t{turn}_final"
        item_id = f"msg_{bot}_t{turn}_final"
        events: list[tuple[str | None, dict]] = []

        def add(kind: str, **fields) -> None:
            events.append((kind, {"type": kind, "sequence_number": len(events), **fields}))

        item = {"id": item_id, "type": "message", "role": "assistant", "status": "in_progress", "content": []}
        part = {"type": "output_text", "text": "", "annotations": [], "logprobs": []}
        indices = {"item_id": item_id, "output_index": 0, "content_index": 0}
        add("response.created", response=_responses_envelope(resp_id, model, "in_progress", [], 1024, 256))
        add("response.output_item.added", output_index=0, item=item)
        add("response.content_part.added", **indices, part=part)
        for delta in deltas:
            add("response.output_text.delta", **indices, delta=delta, logprobs=[])
        whole = "".join(deltas)
        done_part = {**part, "text": whole}
        done_item = {**item, "status": "completed", "content": [done_part]}
        add("response.output_text.done", **indices, text=whole, logprobs=[])
        add("response.content_part.done", **indices, part=done_part)
        add("response.output_item.done", output_index=0, item=done_item)
        add("response.completed", response=_responses_envelope(resp_id, model, "completed", [done_item], 1024, 256))
        return events

    async def _send_anthropic_sse(self, writer: asyncio.StreamWriter, req: dict, encoding: str) -> None:
        model = req.get("model", "claude-sonnet-bench")
        bot, turn, tool_results = _extract_anthropic_turn_info(req)
        res_ids = {r.get("tool_use_id", "") for r in tool_results}
        if not tool_results:
            events = self._anthropic_tool_events(model, bot, turn, 0, self._plan_tool_calls(bot, turn, 0))
        elif not any("_r1_" in cid for cid in res_ids):
            events = self._anthropic_tool_events(model, bot, turn, 1, self._plan_tool_calls(bot, turn, 1))
        else:
            events = self._anthropic_text_events(model, bot, turn, self.corpus.text_deltas(_trailing_int(bot), turn, count=30))
        await self._stream_sse(writer, events, encoding)

    @staticmethod
    def _anthropic_tool_events(
        model: str, bot: str, turn: int, round_idx: int, calls: list[tuple[str, str, dict]]
    ) -> list[tuple[str | None, dict]]:
        events: list[tuple[str | None, dict]] = [_anthropic_start(f"msg_{bot}_t{turn}_r{round_idx}", model, 640)]
        for idx, (call_id, name, args) in enumerate(calls):
            args_str = json.dumps(args, separators=(",", ":"))
            events.append((
                "content_block_start",
                {"type": "content_block_start", "index": idx, "content_block": {"type": "tool_use", "id": call_id, "name": name, "input": {}}},
            ))
            step = max(48, len(args_str) // 3)
            for pos in range(0, len(args_str), step):
                events.append((
                    "content_block_delta",
                    {"type": "content_block_delta", "index": idx, "delta": {"type": "input_json_delta", "partial_json": args_str[pos : pos + step]}},
                ))
            events.append(("content_block_stop", {"type": "content_block_stop", "index": idx}))
        events.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": None}, "usage": {"output_tokens": 120}}))
        events.append(("message_stop", {"type": "message_stop"}))
        return events

    @staticmethod
    def _anthropic_text_events(model: str, bot: str, turn: int, deltas: list[str]) -> list[tuple[str | None, dict]]:
        events: list[tuple[str | None, dict]] = [
            _anthropic_start(f"msg_{bot}_t{turn}_final", model, 1024),
            ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ]
        for delta in deltas:
            events.append(("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": delta}}))
        events.append(("content_block_stop", {"type": "content_block_stop", "index": 0}))
        events.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 256}}))
        events.append(("message_stop", {"type": "message_stop"}))
        return events


# ---------------------------------------------------------------------------
# Daemon & Socket Client Helpers
# ---------------------------------------------------------------------------


class SocketConn:
    """Minimal pipelined AF_UNIX JSONL client for daemon control/queries."""

    def __init__(self, path: str | Path, timeout: float = 30.0):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        self.sock.connect(str(path))
        self.reader = self.sock.makefile("rb")
        self._cond = threading.Condition()
        self._replies: dict[int, dict] = {}
        self._events: list[dict] = []
        self._next_id = 0
        self._closed = False
        self._ready = threading.Event()
        self._thread = threading.Thread(target=self._read_loop, daemon=True)
        self._thread.start()
        if not self._ready.wait(timeout=10.0):
            self.close()
            raise TimeoutError(f"daemon socket {path} did not send ready")

    def _read_loop(self) -> None:
        try:
            for raw in self.reader:
                msg = json.loads(raw)
                with self._cond:
                    if msg.get("event") == "ready":
                        self._ready.set()
                    if "id" in msg and ("result" in msg or "error" in msg):
                        self._replies[msg["id"]] = msg
                    else:
                        self._events.append(msg)
                    self._cond.notify_all()
        except (OSError, ValueError):
            pass
        finally:
            with self._cond:
                self._closed = True
                self._cond.notify_all()

    def many(self, ops: list[tuple[str, dict]], timeout: float = 60.0) -> list[dict]:
        ids, lines = [], []
        for op, params in ops:
            self._next_id += 1
            ids.append(self._next_id)
            lines.append(json.dumps({"id": self._next_id, "op": op, **params}, separators=(",", ":")))
        for at in range(0, len(lines), 128):
            self.sock.sendall(("\n".join(lines[at : at + 128]) + "\n").encode("utf-8"))
        deadline = time.monotonic() + timeout
        with self._cond:
            while not all(i in self._replies for i in ids):
                if self._closed:
                    raise ConnectionError("socket closed while awaiting replies")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError("timed out awaiting socket replies")
                self._cond.wait(rem)
            return [self._replies.pop(i) for i in ids]

    def request(self, op: str, **params) -> dict:
        reply = self.many([(op, params)])[0]
        if "error" in reply:
            raise RuntimeError(f"daemon op {op!r} failed: {reply['error']}")
        return reply["result"]

    def submit_batch(self, ops: list[tuple[str, dict]], label: str = "submit") -> list[dict]:
        replies = self.many(ops)
        bad = [r for r in replies if "error" in r]
        if bad:
            raise RuntimeError(f"{label} failed: {bad[0]}")
        return replies

    def close(self) -> None:
        for fn in (lambda: self.sock.shutdown(socket.SHUT_RDWR), self.reader.close, self.sock.close):
            try:
                fn()
            except OSError:
                pass
        self._thread.join(timeout=1.0)


def _agent_supports_flag(agent_bin: Path, flag: str) -> bool:
    try:
        out = subprocess.run([str(agent_bin), "serve", "--help"], capture_output=True, text=True, timeout=5)
        return flag in (out.stdout + out.stderr)
    except Exception:
        return False


def start_daemon(
    stack: ExitStack,
    agent_bin: Path,
    store: Path,
    socket_path: Path,
    providers: list[str],
    env: dict[str, str],
    extra_flags: list[str] | None = None,
    stderr_path: Path | None = None,
) -> tuple[subprocess.Popen, SocketConn]:
    cmd = [str(agent_bin), "serve", "--store", str(store), "--socket", str(socket_path)]
    for p in providers:
        cmd.extend(["--provider", p])
    if extra_flags:
        cmd.extend(extra_flags)
    err_file = open(stderr_path, "w") if stderr_path else subprocess.DEVNULL
    if stderr_path:
        stack.callback(err_file.close)
    proc = subprocess.Popen(
        cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=err_file, env=env, start_new_session=True
    )
    stack.callback(_terminate_proc, proc, True)
    deadline = time.monotonic() + 10.0
    while True:
        try:
            conn = SocketConn(socket_path)
            stack.callback(conn.close)
            return proc, conn
        except (FileNotFoundError, ConnectionRefusedError, OSError):
            if proc.poll() is not None:
                detail = stderr_path.read_text() if stderr_path and stderr_path.exists() else ""
                raise RuntimeError(f"agent serve exited early ({proc.returncode}): {detail[:400]}")
            if time.monotonic() > deadline:
                raise TimeoutError(f"daemon socket {socket_path} did not appear")
            time.sleep(0.01)


def wait_idle(conn: SocketConn, timeout: float = 60.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        stats = conn.request("stats")
        if stats.get("active_turns", 0) == 0 and stats.get("queued_turns", 0) == 0:
            return
        time.sleep(0.03)
    raise TimeoutError("daemon did not become idle in time")


def seed_workspace(workspace: Path, corpus: Corpus, bots: list[str], turns: int) -> None:
    workspace.mkdir(parents=True, exist_ok=True)
    for name, content in corpus.workspace_files.items():
        (workspace / name).write_text(content, encoding="utf-8")
    (workspace / "dashboard.png").write_bytes(corpus.workspace_png)
    for bot in bots:
        markers = "\n".join(f"- MARKER_{bot}_TURN_{t}: pending review" for t in range(turns))
        (workspace / f"scratch_{bot}.md").write_text(f"# Scratch for {bot}\n\n{markers}\n", encoding="utf-8")


def verify_all_turns_completed(conn: SocketConn, bots: list[str], expected_turns: int, timeout: float = 30.0) -> None:
    deadline = time.monotonic() + timeout
    while True:
        pending = False
        for bot in bots:
            turns = conn.request("turns", bot=bot, limit=64).get("turns", [])
            if len(turns) < expected_turns or any(t.get("status") in ("running", "queued") for t in turns):
                pending = True
                break
            bad = [t for t in turns if t.get("status") != "completed"]
            if bad:
                raise AssertionError(f"bot {bot} had non-completed turns: {bad[:2]}")
        if not pending:
            return
        if time.monotonic() >= deadline:
            raise TimeoutError(f"timed out waiting for {len(bots)} bots to reach {expected_turns} completed turns")
        time.sleep(0.02)


# ---------------------------------------------------------------------------
# Benchmark Cases
# ---------------------------------------------------------------------------


def _run_provider_http_case(
    agent_bin: Path,
    corpus: Corpus,
    family: str,
    provider_name: str,
    model_name: str,
    api_key_env: str,
    req_encoding: str | None,
) -> dict:
    started = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix=f"nbr-{family}-", dir="/tmp") as tmp, ExitStack() as stack:
        root = Path(tmp)
        home, ws = root / "home", root / "ws"
        (home / ".agent").mkdir(parents=True)
        bots, turns_per_bot = [f"{provider_name}-{i}" for i in range(4)], 4
        seed_workspace(ws, corpus, bots, turns_per_bot)

        mock = MockHttpServer(corpus, mode="workload")
        stack.callback(mock.close)
        proxy = RawByteProxy.tcp(mock.port)
        stack.callback(proxy.close)

        env = clean_env(HOME=str(home), **{api_key_env: "nbr-bench-key"})
        extra_flags: list[str] = []
        if req_encoding:
            eff_enc = ("zstd" if family == "responses" else "gzip") if req_encoding == "auto" else req_encoding
            env["AGENT_PROVIDER_REQUEST_ENCODING"] = eff_enc
            if _agent_supports_flag(agent_bin, "--provider-request-encoding"):
                extra_flags.extend(["--provider-request-encoding", eff_enc])

        _, conn = start_daemon(
            stack, agent_bin, root / "state.sqlite", root / "d.sock",
            providers=[f"{provider_name}={family},http://127.0.0.1:{proxy.port}/v1"],
            env=env, extra_flags=extra_flags, stderr_path=root / "daemon.err",
        )
        conn.many([
            ("create", {"bot": bot, "workspace": str(ws), "model": f"{provider_name}/{model_name}", "instructions": corpus.instructions, "tools": ["read", "write", "edit", "shell"]})
            for bot in bots
        ])
        for turn in range(turns_per_bot):
            conn.submit_batch([
                ("submit", {
                    "bot": bot, "request_id": f"{bot}-t{turn}", "delivery": "reject",
                    "prompt": f"[NBR bot={bot} turn={turn}] Inspect the workspace slice and dashboard screenshot, update notes and scratch markers, and summarize.",
                })
                for bot in bots
            ])
            wait_idle(conn, timeout=60.0)

        verify_all_turns_completed(conn, bots, turns_per_bot)
        tx, rx = proxy.close(drain_s=0.05)
    return _case_result(tx, rx, started)


def case_provider_responses_http(agent_bin: Path, corpus: Corpus, req_encoding: str | None) -> dict:
    return _run_provider_http_case(agent_bin, corpus, "responses", "openai", "gpt-5-bench", "OPENAI_API_KEY", req_encoding)


def case_provider_anthropic_http(agent_bin: Path, corpus: Corpus, req_encoding: str | None) -> dict:
    return _run_provider_http_case(agent_bin, corpus, "anthropic", "anthropic", "claude-sonnet-bench", "ANTHROPIC_API_KEY", req_encoding)


def case_provider_http_aux(agent_bin: Path, corpus: Corpus) -> dict:
    """Measure `/v1/models` (~250 KiB) via `agent models --discover` + `web_fetch` (~150 KiB HTML)."""
    started = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix="nbr-http-aux-", dir="/tmp") as tmp, ExitStack() as stack:
        root = Path(tmp)
        home, ws = root / "home", root / "ws"
        (home / ".agent").mkdir(parents=True)
        ws.mkdir()

        aux_mock = MockHttpServer(corpus, mode="web_fetch")
        stack.callback(aux_mock.close)
        proxy = RawByteProxy.tcp(aux_mock.port)
        stack.callback(proxy.close)

        fetch_url = f"http://127.0.0.1:{proxy.port}/docs/architecture.html"
        driver_mock = MockHttpServer(corpus, mode="web_fetch", fetch_url=fetch_url)
        stack.callback(driver_mock.close)

        env = clean_env(HOME=str(home), OPENAI_API_KEY="nbr-bench-key", DRIVER_API_KEY="nbr-bench-key")
        sock = root / "d.sock"
        _, conn = start_daemon(
            stack, agent_bin, home / ".agent/state.sqlite", sock,
            providers=[
                f"openai=responses,http://127.0.0.1:{proxy.port}/v1",
                f"driver=responses,http://127.0.0.1:{driver_mock.port}/v1",
            ],
            env=env, stderr_path=root / "daemon.err",
        )

        res = subprocess.run(
            [str(agent_bin), "models", "--discover", "--socket", str(sock), "--no-spawn"],
            env=env, capture_output=True, text=True, timeout=20, check=True,
        )
        if "openai/" not in res.stdout:
            raise AssertionError(f"models --discover returned unexpected output: {res.stdout[:200]}")

        conn.request(
            "create", bot="fetcher", workspace=str(ws), model="driver/bench-model",
            instructions="Fetch the requested architecture documentation page.", tools=["web_fetch"],
        )
        conn.request(
            "submit", bot="fetcher", request_id="wf-1", delivery="reject",
            prompt=f"[WEBFETCH bot=fetcher turn=0] Read {fetch_url} and summarize.",
        )
        wait_idle(conn, timeout=30.0)
        verify_all_turns_completed(conn, ["fetcher"], 1)
        tx, rx = proxy.close(drain_s=0.05)
    return _case_result(tx, rx, started)


def case_daemon_socket_stream(agent_bin: Path, corpus: Corpus) -> dict:
    """AF_UNIX RawByteProxy: 6 bots × 3 realistic tool turns with per-bot `follow` + 1 `follow --all`."""
    started = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix="nbr-sock-stream-", dir="/tmp") as tmp, ExitStack() as stack:
        root = Path(tmp)
        home, ws = root / "home", root / "ws"
        (home / ".agent").mkdir(parents=True)
        bots, turns_per_bot = [f"stream-{i}" for i in range(6)], 3
        seed_workspace(ws, corpus, bots, turns_per_bot)

        mock = MockHttpServer(corpus, mode="workload")
        stack.callback(mock.close)

        env = clean_env(HOME=str(home), OPENAI_API_KEY="nbr-bench-key")
        store, real_sock, proxy_sock = root / "state.sqlite", root / "real.sock", root / "proxy.sock"
        _, real_conn = start_daemon(
            stack, agent_bin, store, real_sock,
            providers=[f"openai=responses,http://127.0.0.1:{mock.port}/v1"],
            env=env, stderr_path=root / "daemon.err",
        )
        proxy = RawByteProxy.unix(proxy_sock, real_sock)
        stack.callback(proxy.close)

        client_conn = SocketConn(proxy_sock)
        stack.callback(client_conn.close)
        client_conn.many([
            ("create", {"bot": bot, "workspace": str(ws), "model": "openai/gpt-5-bench", "instructions": corpus.instructions, "tools": ["read", "write", "edit", "shell"]})
            for bot in bots
        ])

        per_bot_followers: list[SocketConn] = []
        for bot in bots:
            fconn = SocketConn(proxy_sock)
            stack.callback(fconn.close)
            fconn.request("follow", bot=bot, after=0)
            deadline = time.monotonic() + 10.0
            with fconn._cond:
                while not any(e.get("event") == "follow_live" for e in fconn._events):
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        raise TimeoutError(f"per-bot follower {bot} never reached follow_live")
                    fconn._cond.wait(rem)
            per_bot_followers.append(fconn)

        all_proc = subprocess.Popen(
            [str(agent_bin), "follow", "--all", "--after", "0", "--store", str(store), "--socket", str(proxy_sock), "--no-spawn"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env,
        )
        stack.callback(_terminate_proc, all_proc, False)
        all_state = {"finished": 0, "live": threading.Event(), "done": threading.Event()}
        want_all = len(bots) * turns_per_bot

        def drain_all() -> None:
            assert all_proc.stdout is not None
            for raw in all_proc.stdout:
                try:
                    ev = json.loads(raw)
                except ValueError:
                    continue
                if ev.get("event") == "follow_live":
                    all_state["live"].set()
                elif ev.get("event") == "turn_finished":
                    all_state["finished"] += 1
                    if all_state["finished"] >= want_all:
                        all_state["done"].set()

        all_thread = threading.Thread(target=drain_all, daemon=True)
        all_thread.start()
        if not all_state["live"].wait(timeout=10.0):
            raise TimeoutError("follow --all subscriber never reached follow_live")

        for turn in range(turns_per_bot):
            client_conn.submit_batch([
                ("submit", {
                    "bot": bot, "request_id": f"{bot}-t{turn}", "delivery": "reject",
                    "prompt": f"[NBR bot={bot} turn={turn}] Inspect workspace files, write notes, edit scratch marker, and summarize.",
                })
                for bot in bots
            ])
            wait_idle(real_conn, timeout=60.0)

        for bot, fconn in zip(bots, per_bot_followers):
            deadline = time.monotonic() + 15.0
            with fconn._cond:
                while sum(1 for e in fconn._events if e.get("event") == "turn_finished") < turns_per_bot:
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        raise TimeoutError(f"per-bot follower {bot} missed turn_finished events")
                    fconn._cond.wait(rem)
            fconn.close()

        if not all_state["done"].wait(timeout=15.0):
            raise TimeoutError(f"follow --all only received {all_state['finished']}/{want_all} turn_finished events")
        _terminate_proc(all_proc, pg=False)
        all_thread.join(timeout=1.0)
        verify_all_turns_completed(real_conn, bots, turns_per_bot)
        client_conn.close()
        tx, rx = proxy.close(drain_s=0.05)
    return _case_result(tx, rx, started)


def case_daemon_socket_fleet(agent_bin: Path, corpus: Corpus) -> dict:
    """AF_UNIX RawByteProxy over a 60-bot store (20 with multi-turn history + relations)."""
    with tempfile.TemporaryDirectory(prefix="nbr-sock-fleet-", dir="/tmp") as tmp, ExitStack() as stack:
        root = Path(tmp)
        home, ws = root / "home", root / "ws"
        (home / ".agent").mkdir(parents=True)
        bots = [f"fleet-{i:02d}" for i in range(60)]
        active_bots = bots[:20]
        seed_workspace(ws, corpus, active_bots, 2)

        mock = MockHttpServer(corpus, mode="fleet")
        stack.callback(mock.close)

        env = clean_env(HOME=str(home), OPENAI_API_KEY="nbr-bench-key")
        real_sock, proxy_sock = root / "real.sock", root / "proxy.sock"
        _, setup_conn = start_daemon(
            stack, agent_bin, root / "state.sqlite", real_sock,
            providers=[f"openai=responses,http://127.0.0.1:{mock.port}/v1"],
            env=env, stderr_path=root / "daemon.err",
        )

        # Unproxied setup phase.
        setup_conn.many([
            ("create", {"bot": bot, "workspace": str(ws), "model": "openai/gpt-5-bench", "instructions": corpus.instructions, "tools": ["read", "write", "shell"]})
            for bot in bots
        ])
        for turn in range(2):
            for wave_start in (0, 10):
                setup_conn.submit_batch([
                    ("submit", {
                        "bot": bot, "request_id": f"{bot}-t{turn}", "delivery": "reject",
                        "prompt": f"[FLEET bot={bot} turn={turn}] Review workspace file and write status summary.",
                    })
                    for bot in active_bots[wave_start : wave_start + 10]
                ], label="fleet submit")
            wait_idle(setup_conn, timeout=60.0)
        verify_all_turns_completed(setup_conn, active_bots, 2)

        bot_nodes: dict[str, list[int]] = {}
        for bot in active_bots:
            nodes = [n["node"] for n in setup_conn.request("history_nodes", bot=bot, limit=100).get("nodes", [])]
            if len(nodes) < 2:
                raise AssertionError(f"expected >= 2 history nodes for {bot}, got {nodes}")
            bot_nodes[bot] = nodes
            setup_conn.request(
                "relate", bot=bot, at=nodes[-1], request_id=f"rel-{bot}-1", kind="review_note",
                target={"node": nodes[0]}, body={"status": "verified", "summary": f"Checked {bot} initial turn output."},
            )
            setup_conn.request(
                "relate", bot=bot, at=nodes[-1], request_id=f"rel-{bot}-2", kind="artifact_link",
                target={"node": nodes[1]}, body={"path": f"fleet_{bot}_t0.md", "bytes": 700},
            )

        # Proxied measurement phase.
        started = time.perf_counter()
        proxy = RawByteProxy.unix(proxy_sock, real_sock)
        stack.callback(proxy.close)
        qconn = SocketConn(proxy_sock)
        stack.callback(qconn.close)

        listed_bots, after = [], None
        while True:
            page = qconn.request("bots", limit=32, **({"after": after} if after is not None else {}))
            listed_bots.extend(page.get("bots", []))
            after = page.get("next_after")
            if after is None:
                break
        if len(listed_bots) != 60:
            raise AssertionError(f"expected 60 bots, got {len(listed_bots)}")

        for bot in active_bots:
            qconn.request("turns", bot=bot, limit=64)
            qconn.request("events", bot=bot, after=0, limit=200)
            qconn.request("inspect", bot=bot)
            qconn.request("history_items", bot=bot, nodes=bot_nodes[bot])
            qconn.request("relations", bot=bot, kinds=["review_note", "artifact_link"], limit=64)

        qconn.request("relations", bot="fleet-*", kinds=["review_note", "artifact_link"], limit=100)
        qconn.request("stats")
        qconn.close()
        tx, rx = proxy.close(drain_s=0.05)
    return _case_result(tx, rx, started)


# Byte-counting SONNY_LINK_SSH pipe shim (raw 65536-byte chunks, never inspects framing).
SSH_PIPE_SHIM = r'''
import json, os, shlex, signal, subprocess, sys, threading
from pathlib import Path

peer = sys.argv[sys.argv.index("--") + 1]
os.environ["HOME"] = str(Path(os.environ["PEER_ROOT"]) / peer)
args = shlex.split(sys.argv[-1])
stats_path = Path(os.environ["SSH_STATS_PATH"])

lock = threading.Lock()
counts = {"tx_bytes": 0, "rx_bytes": 0}

def flush_stats(*_):
    with lock:
        snap = dict(counts)
    tmp = stats_path.with_suffix(".tmp")
    tmp.write_text(json.dumps(snap))
    tmp.replace(stats_path)

signal.signal(signal.SIGUSR1, flush_stats)
relay = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
Path(os.environ["SSH_SHIM_PID"]).write_text(str(os.getpid()))

def pump(src_fd, dst_fd, key, close_dst=False):
    try:
        while True:
            chunk = os.read(src_fd, 65536)
            if not chunk:
                break
            with lock:
                counts[key] += len(chunk)
            view = memoryview(chunk)
            while view:
                view = view[os.write(dst_fd, view):]
    except OSError:
        pass
    finally:
        if close_dst:
            try:
                os.close(dst_fd)
            except OSError:
                pass

t_tx = threading.Thread(target=pump, args=(0, relay.stdin.fileno(), "tx_bytes", True), daemon=True)
t_rx = threading.Thread(target=pump, args=(relay.stdout.fileno(), 1, "rx_bytes", False), daemon=True)
t_tx.start()
t_rx.start()

def on_term(*_):
    flush_stats()
    try:
        relay.terminate()
    except OSError:
        pass

signal.signal(signal.SIGTERM, on_term)
t_tx.join()
t_rx.join()
relay.wait()
flush_stats()
'''


def _link_call(proxy_sock: Path, proof_dir: Path, payload_bytes: bytes) -> dict:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(60.0)
        conn.connect(str(proxy_sock))
        with conn.makefile("rb") as reader:
            challenge = json.loads(reader.readline())["challenge"]
            (proof_dir / challenge).touch(exist_ok=False)
            conn.sendall((json.dumps({"proof": challenge}) + "\n").encode("utf-8"))
            conn.sendall(payload_bytes)
            for raw in reader:
                msg = json.loads(raw)
                if "done" in msg:
                    return msg["done"]
                if "error" in msg:
                    raise RuntimeError(f"sonny link call error: {msg['error']}")
            raise EOFError("link socket closed before done reply")


def _link_open_req(name: str, data_b64: str) -> bytes:
    return (
        json.dumps({"call": {"tool": "open", "payload": {"file": {"name": name, "data": data_b64}}}}, separators=(",", ":"))
        .encode("utf-8")
        + b"\n"
    )


def _link_file_req(path: Path) -> bytes:
    return json.dumps({"call": {"tool": "file", "payload": {"path": str(path)}}}, separators=(",", ":")).encode("utf-8") + b"\n"


def case_sonny_link(agent_bin: Path, sonny_bin: Path, corpus: Corpus) -> dict:
    """Measure end-to-end Sonny link (`sonny tool-host` <-> `sonny link serve`):
    15 small ~2 KiB JSON calls + 256 KiB code/JSON transfer + 256 KiB PNG transfer.
    """
    started = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix="nbr-sonny-link-", dir="/tmp") as tmp, ExitStack() as stack:
        root = Path(tmp)
        lender_home, peer_home = root / "lender", root / "peer0"
        (lender_home / ".agent").mkdir(parents=True)
        peer_home.mkdir(parents=True)
        (lender_home / ".agent/config.toml").write_text(
            f'[sonny.links.peer0]\nhost="peer0"\nmachine="lender"\ncommand={json.dumps(str(sonny_bin))}\n',
            encoding="utf-8",
        )

        ssh_shim = root / "ssh_shim"
        ssh_shim.write_text(f"#!{sys.executable}\n{SSH_PIPE_SHIM}", encoding="utf-8")
        ssh_shim.chmod(0o700)
        xdg_open = root / "xdg-open"
        xdg_open.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        xdg_open.chmod(0o700)

        ssh_stats_path, ssh_pid_path = root / "ssh_stats.json", root / "ssh_shim.pid"
        env = clean_env(
            HOME=str(lender_home), AGENT_BIN=str(agent_bin), SONNY_LINK_SSH=str(ssh_shim),
            PEER_ROOT=str(root), SSH_STATS_PATH=str(ssh_stats_path), SSH_SHIM_PID=str(ssh_pid_path),
            PATH=f"{root}:{os.environ.get('PATH', '')}",
        )

        store, daemon_sock = lender_home / "state.sqlite", root / "d.sock"
        start_daemon(stack, agent_bin, store, daemon_sock, ["openai=responses,http://127.0.0.1:1/v1"], env, stderr_path=root / "daemon.err")

        host_err = open(root / "tool-host.err", "w")
        stack.callback(host_err.close)
        host = subprocess.Popen(
            [str(sonny_bin), "tool-host", "--store", str(store), "--socket", str(daemon_sock)],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=host_err, start_new_session=True,
        )
        stack.callback(_terminate_proc, host, True)

        links_dir = peer_home / ".agent/links"
        ready_json, link_sock = links_dir / "lender.json", links_dir / "lender.sock"
        deadline = time.monotonic() + 20.0
        while not (ready_json.exists() and link_sock.exists() and ssh_pid_path.exists()):
            if host.poll() is not None:
                raise RuntimeError(f"sonny tool-host exited early ({host.returncode}): {(root / 'tool-host.err').read_text()[:400]}")
            if time.monotonic() > deadline:
                raise TimeoutError("timed out waiting for sonny link to come up")
            time.sleep(0.02)

        proxy_sock = root / "link_proxy.sock"
        sock_proxy = RawByteProxy.unix(proxy_sock, link_sock)
        stack.callback(sock_proxy.close)
        proof_dir = links_dir / ".proof"
        opened_dir = lender_home / ".agent/sonny/links/opened"

        small_json = json.dumps({
            "kind": "control_snapshot",
            "summary": corpus.realistic_arg_text(1, size=900),
            "notes": corpus.realistic_arg_text(7, size=900),
            "metrics": {"active": 6, "queued": 0, "rss_mib": 24.5},
        }, separators=(",", ":")).encode("utf-8")
        small_file = lender_home / "control_fixture.json"
        small_file.write_bytes(small_json)

        # 1. 15 small control/tool calls (~2 KiB JSON each): 8 `open` + 7 `file`.
        for i in range(8):
            ctrl_doc = json.dumps(
                {"call_index": i, "op": "control_sync", "excerpt": corpus.realistic_arg_text(10 + i, size=1850)},
                separators=(",", ":"),
            ).encode("utf-8")
            name = f"ctrl_{i:02d}.json"
            done = _link_call(proxy_sock, proof_dir, _link_open_req(name, base64.b64encode(ctrl_doc).decode("ascii")))
            if done.get("output") != f"opened {name}":
                raise AssertionError(f"unexpected open output: {done}")

        small_b64 = base64.b64encode(small_json).decode("ascii")
        file_req = _link_file_req(small_file)
        for _ in range(7):
            done = _link_call(proxy_sock, proof_dir, file_req)
            if done.get("output", {}).get("data") != small_b64:
                raise AssertionError("small file transfer mismatch")

        # 2. 256 KiB code/JSON transfer + 3. 256 KiB PNG transfer (upload + download each).
        for fname, raw_bytes in (("bundle_256k.json", corpus.link_code_json), ("screenshot_256k.png", corpus.link_png)):
            b64 = base64.b64encode(raw_bytes).decode("ascii")
            done = _link_call(proxy_sock, proof_dir, _link_open_req(fname, b64))
            if done.get("output") != f"opened {fname}":
                raise AssertionError(f"unexpected upload reply for {fname}: {done}")
            (saved,) = opened_dir.glob(f"*-{fname}")
            done = _link_call(proxy_sock, proof_dir, _link_file_req(saved))
            if done.get("output", {}).get("data") != b64:
                raise AssertionError(f"download mismatch for {fname}")

        os.kill(int(ssh_pid_path.read_text().strip()), signal.SIGUSR1)
        deadline = time.monotonic() + 5.0
        while not ssh_stats_path.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        if not ssh_stats_path.exists():
            raise TimeoutError("SSH pipe shim did not write stats")
        ssh_counts = json.loads(ssh_stats_path.read_text())
        sock_tx, sock_rx = sock_proxy.close(drain_s=0.05)

    ssh_tx, ssh_rx = int(ssh_counts["tx_bytes"]), int(ssh_counts["rx_bytes"])
    return _case_result(
        ssh_tx + sock_tx,
        ssh_rx + sock_rx,
        started,
        detail={"ssh_tx_bytes": ssh_tx, "ssh_rx_bytes": ssh_rx, "socket_tx_bytes": sock_tx, "socket_rx_bytes": sock_rx},
    )


def case_sonny_lookout(agent_bin: Path, sonny_bin: Path, corpus: Corpus) -> dict:
    """AF_UNIX RawByteProxy on `AGENT_SOCKET` passed to `sonny lookout`.

    2 projects × 5 tasks + 20 unheard bots doing realistic `shell`/`read`/`write`
    tool calls (~1 KiB args) plus `ask`/`margin` calls; measures startup + live bytes.
    """
    with tempfile.TemporaryDirectory(prefix="nbr-lookout-", dir="/tmp") as tmp, ExitStack() as stack:
        root = Path(tmp)
        home, ws = root / "home", root / "ws"
        (home / ".agent").mkdir(parents=True)

        leads = [f"p{p}.lead" for p in range(2)]
        tasks = [f"p{p}.t{t}" for p in range(2) for t in range(5)]
        unheard = [f"u{i}" for i in range(20)]
        seed_workspace(ws, corpus, tasks + unheard, 2)

        mock = MockHttpServer(corpus, mode="lookout")
        stack.callback(mock.close)

        env = clean_env(HOME=str(home), OPENAI_API_KEY="nbr-bench-key")
        store, real_sock, proxy_sock = root / "state.sqlite", root / "real.sock", root / "lookout_proxy.sock"
        _, ctrl = start_daemon(
            stack, agent_bin, store, real_sock,
            providers=[f"openai=responses,http://127.0.0.1:{mock.port}/v1"],
            env=env, stderr_path=root / "daemon.err",
        )

        declared_tools = [
            {
                "name": "ask",
                "description": "Ask the person a question with options.",
                "parameters": {
                    "type": "object",
                    "properties": {"question": {"type": "string"}, "options": {"type": "array"}, "recommended": {"type": "integer"}},
                    "required": ["question", "options"],
                },
                "result": "asked",
            },
            {
                "name": "margin",
                "description": "Post a margin status note for this task.",
                "parameters": {
                    "type": "object",
                    "properties": {"id": {"type": "string"}, "text": {"type": "string"}},
                    "required": ["id", "text"],
                },
                "result": "ok",
            },
        ]

        ctrl.many(
            [("create", {"bot": b, "workspace": str(ws), "model": "openai/gpt-5-bench", "instructions": "Project lead coordinating tasks.", "tools": ["read"]}) for b in leads]
            + [("create", {"bot": b, "workspace": str(ws), "model": "openai/gpt-5-bench", "instructions": "Project task worker.", "tools": ["read", "write", "shell"], "declare": declared_tools}) for b in tasks]
            + [("create", {"bot": b, "workspace": str(ws), "model": "openai/gpt-5-bench", "instructions": "Background unheard bot.", "tools": ["read", "write", "shell"]}) for b in unheard]
        )

        sub_dir = Path(f"{store}.lookout")
        sub_dir.mkdir(exist_ok=True)
        for p in range(2):
            (sub_dir / f"p{p}.lead.json").write_text(
                json.dumps({"subscriptions": [{"name": "tasks", "tasks_of": [f"p{p}.lead"], "agents": [f"p{p}.*"]}]}),
                encoding="utf-8",
            )

        lead_replies = ctrl.many([
            ("submit", {"bot": lead, "request_id": f"init-{lead}", "delivery": "reject", "prompt": "ready"})
            for lead in leads
        ])
        from_turn = {lead: r["result"]["turn"] for lead, r in zip(leads, lead_replies)}
        wait_idle(ctrl, timeout=30.0)

        def lookout_round_ops(prefix: str, rnd: int) -> list[tuple[str, dict]]:
            return (
                [
                    ("submit", {
                        "bot": task, "request_id": f"{prefix}-{task}", "delivery": "reject",
                        "prompt": f"[LOOKOUT_TASK bot={task} round={rnd}] Execute round {rnd}.",
                        "from": {"bot": task.split(".")[0] + ".lead", "turn": from_turn[task.split(".")[0] + ".lead"]},
                    })
                    for task in tasks
                ]
                + [
                    ("submit", {
                        "bot": bot, "request_id": f"{prefix}-{bot}", "delivery": "reject",
                        "prompt": f"[LOOKOUT_UNHEARD bot={bot} round={rnd}] Execute round {rnd}.",
                    })
                    for bot in unheard
                ]
            )

        # Seed 1 history round before lookout starts.
        ctrl.submit_batch(lookout_round_ops("hist", 0), label="lookout history submit")
        wait_idle(ctrl, timeout=60.0)

        # Measurement phase: proxy AGENT_SOCKET for `sonny lookout`.
        started = time.perf_counter()
        proxy = RawByteProxy.unix(proxy_sock, real_sock)
        stack.callback(proxy.close)

        lookout_out = open(root / "lookout.out", "w")
        stack.callback(lookout_out.close)
        lookout = subprocess.Popen(
            [str(sonny_bin), "lookout", "--store", str(store)],
            stdin=subprocess.DEVNULL, stdout=lookout_out, stderr=lookout_out,
            env=dict(env, AGENT_SOCKET=str(proxy_sock)), start_new_session=True,
        )
        stack.callback(_terminate_proc, lookout, True)

        jsonl_path = Path(f"{store}.lookout.jsonl")
        deadline = time.monotonic() + 20.0
        while time.monotonic() < deadline:
            if lookout.poll() is not None:
                raise RuntimeError(f"sonny lookout exited early ({lookout.returncode}): {(root / 'lookout.out').read_text()[:400]}")
            if jsonl_path.exists():
                whole = jsonl_path.read_text().rpartition("\n")[0]
                if sum(1 for line in whole.splitlines() if line.strip() and json.loads(line).get("seated")) >= 2:
                    break
            time.sleep(0.05)
        else:
            raise TimeoutError("sonny lookout did not seat both leads in time")
        time.sleep(0.25)

        for rnd in (1, 2):
            ctrl.submit_batch(lookout_round_ops(f"live-r{rnd}", rnd), label="lookout submit")
            wait_idle(ctrl, timeout=60.0)

        quiet_since, last_bytes = None, None
        settle_deadline = time.monotonic() + 15.0
        while time.monotonic() < settle_deadline:
            stats = ctrl.request("stats")
            busy = stats.get("active_turns", 0) + stats.get("queued_turns", 0)
            cur_bytes = proxy.counts()
            if busy == 0 and cur_bytes == last_bytes:
                if quiet_since is None:
                    quiet_since = time.monotonic()
                elif time.monotonic() - quiet_since >= 0.75:
                    break
            else:
                quiet_since, last_bytes = None, cur_bytes
            time.sleep(0.1)

        _terminate_proc(lookout, pg=True)
        tx, rx = proxy.close(drain_s=0.05)
    return _case_result(tx, rx, started)


def run_voice_bench(voice_bin: Path, selected: set[str]) -> dict[str, dict]:
    data = json.loads(subprocess.check_output([str(voice_bin)], text=True, timeout=60))
    return {
        name: {
            "tx_bytes": int(data[name]["tx_bytes"]),
            "rx_bytes": int(data[name]["rx_bytes"]),
            "total_bytes": int(data[name]["total_bytes"]),
            "wall_ms": float(data[name].get("wall_ms", 0.0)),
        }
        for name in VOICE_CASES
        if name in selected and name in data
    }


# ---------------------------------------------------------------------------
# Main CLI
# ---------------------------------------------------------------------------


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", type=Path, default=REPO_ROOT / ".local/target/release/agent", help="Path to `agent` binary")
    parser.add_argument("--sonny", type=Path, default=REPO_ROOT / ".local/target/release/sonny", help="Path to `sonny` binary")
    parser.add_argument("--voice-bench-bin", type=Path, default=None, help="Optional path to compiled `nbr_wire_bench` voice example binary")
    parser.add_argument("--only", type=str, default="", help=f"Comma-separated subset of cases ({','.join(ALL_CASES)})")
    parser.add_argument("--provider-request-encoding", type=str, default=None, help="Optional provider request Content-Encoding to pass via env/flag if supported")
    parser.add_argument("--out", type=Path, default=None, help="Output JSON file path (prints to stdout if omitted)")
    args = parser.parse_args()

    if args.only:
        requested = [c.strip() for c in args.only.split(",") if c.strip()]
        unknown = [c for c in requested if c not in ALL_CASES]
        if unknown:
            parser.error(f"unknown --only case(s): {', '.join(unknown)}")
        selected = set(requested)
    else:
        selected = set(CORE_CASES) | (set(VOICE_CASES) if args.voice_bench_bin is not None else set())

    agent_bin = args.agent.resolve()
    sonny_bin = args.sonny.resolve()
    if (selected & set(CORE_CASES)) and not agent_bin.is_file():
        parser.error(f"--agent binary not found: {agent_bin}")
    if (selected & {"sonny_link", "sonny_lookout"}) and not sonny_bin.is_file():
        parser.error(f"--sonny binary not found: {sonny_bin}")

    corpus = Corpus()
    cases: dict[str, dict] = {}
    dispatch = (
        ("provider_responses_http", lambda: case_provider_responses_http(agent_bin, corpus, args.provider_request_encoding)),
        ("provider_anthropic_http", lambda: case_provider_anthropic_http(agent_bin, corpus, args.provider_request_encoding)),
        ("provider_http_aux", lambda: case_provider_http_aux(agent_bin, corpus)),
        ("daemon_socket_stream", lambda: case_daemon_socket_stream(agent_bin, corpus)),
        ("daemon_socket_fleet", lambda: case_daemon_socket_fleet(agent_bin, corpus)),
        ("sonny_link", lambda: case_sonny_link(agent_bin, sonny_bin, corpus)),
        ("sonny_lookout", lambda: case_sonny_lookout(agent_bin, sonny_bin, corpus)),
    )

    for name, runner in dispatch:
        if name not in selected:
            continue
        log(f"running {name} ...")
        res = runner()
        if res["tx_bytes"] <= 0 or res["rx_bytes"] <= 0:
            raise AssertionError(f"case {name} reported zero wire bytes: {res}")
        cases[name] = res
        log(f"  {name}: tx={res['tx_bytes']:,} rx={res['rx_bytes']:,} total={res['total_bytes']:,} ({res['wall_ms']:.1f} ms)")

    if selected & set(VOICE_CASES):
        if args.voice_bench_bin is None:
            parser.error("voice cases selected without --voice-bench-bin")
        voice_bin = args.voice_bench_bin.resolve()
        if not voice_bin.is_file():
            parser.error(f"--voice-bench-bin not found: {voice_bin}")
        log("running voice cases ...")
        for name, res in run_voice_bench(voice_bin, selected).items():
            if res["tx_bytes"] <= 0 or res["rx_bytes"] <= 0:
                raise AssertionError(f"case {name} reported zero wire bytes: {res}")
            cases[name] = res
            log(f"  {name}: tx={res['tx_bytes']:,} rx={res['rx_bytes']:,} total={res['total_bytes']:,} ({res['wall_ms']:.1f} ms)")

    doc = {
        "schema": "nbr_wire_v1",
        "git_sha": git_sha(),
        "cases": cases,
        "totals": {
            "tx_bytes": sum(c["tx_bytes"] for c in cases.values()),
            "rx_bytes": sum(c["rx_bytes"] for c in cases.values()),
            "total_bytes": sum(c["total_bytes"] for c in cases.values()),
        },
    }
    encoded = json.dumps(doc, indent=2) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(encoded, encoding="utf-8")
        log(f"wrote {args.out}")
    else:
        sys.stdout.write(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
