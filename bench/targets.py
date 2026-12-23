"""Resolve installed engines without reading personal provider configuration."""

import functools
import hashlib
import mmap
import os
import json
import platform
from pathlib import Path
import shutil
import subprocess
import tempfile
from .profiles import profile


def file_hash(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


CLAUDE_CODE_VERSION = '2.1.316'
PI_VERSION = '1.4.0'
# Native wire protocol each engine speaks to the synthetic provider.
PROTOCOLS = {'fx': 'gateway', 'claude-code': 'anthropic_messages'}


def engine_protocol(engine):
    return PROTOCOLS.get(engine, 'responses')


# Where a Sonny build keeps its settings and files: `~/.sonny`, or
# `~/.agent` (its files in `~/.agent/sonny`) for one from before Sonny had a
# home of its own. A bench that runs both writes settings to each.
SONNY_HOMES = ('.sonny', '.agent')


@functools.cache
def moves_home(sonny):
    """Whether the Sonny build `sonny` moves an install in `~/.agent` to
    `~/.sonny` (0.13.0 on): one that does refuses to start where both are,
    known by the notice it gives once moved."""
    with open(sonny, 'rb') as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as text:
        return text.find(b"Sonny's home moved from ~/.agent to ~/.sonny") >= 0


def sonny_homes(sonny=None):
    """The homes the build `sonny` may read: `~/.sonny` alone for one that
    moves `~/.agent` there, else each."""
    return ('.sonny',) if sonny and moves_home(str(sonny)) else SONNY_HOMES


def sonny_settings(home, text, sonny=None):
    """Add `text` to Sonny's settings in each home the build `sonny` may
    read."""
    for name in sonny_homes(sonny):
        (home / name).mkdir(parents=True, exist_ok=True)
        with open(home / name / 'config.toml', 'a') as config:
            config.write(text)


def sonny_files(home, name):
    """Sonny's file or folder `name` in each place a build may keep it."""
    return [home / '.sonny' / name, home / '.agent/sonny' / name]


def sonny_file(home, name):
    """Sonny's file or folder `name` where the build that ran made it."""
    new, old = sonny_files(home, name)
    return old if old.exists() and not new.exists() else new


def clean_env():
    # Do not inherit API credentials, proxies, Node injection, or tracing config.
    return {key: os.environ[key] for key in ("PATH", "TMPDIR", "LANG", "LC_ALL", "SYSTEMROOT")
            if key in os.environ}


def engine_target(engine, root, binary=None):
    if engine == "rust":
        executable = binary.resolve() if binary else root / ".local/target/release/agent"
        if not executable.exists():
            raise ValueError("build the Rust release target with cargo build --release --locked first")
        metadata = {"engine": "rust", "comparison_profile": profile(engine), "durability": "sqlite_full", "tools_exercised": False,
                    "binary_sha256": file_hash(executable),
                    "cargo_lock_sha256": None if binary else file_hash(root / "Cargo.lock"),
                    "version": subprocess.check_output([str(executable), "--version"],
                        env=clean_env(), text=True, timeout=5).strip()}
        # The daemon itself; the runner appends the store path and provider
        # endpoint once they exist and drives the stdio protocol.
        return [str(executable), "serve"], metadata, None
    node = shutil.which("node")
    if not node:
        raise ValueError("Node.js is required for engine adapters")
    metadata = {"engine": engine, "comparison_profile": profile(engine), "node_sha256": file_hash(Path(node).resolve()),
                "node_version": subprocess.check_output([node, "--version"],
                    env=clean_env(), text=True, timeout=5).strip(),
                "durability": "ephemeral", "tools_exercised": False}
    command = [node, str(root / "bench" / "adapters" / f"{engine}.mjs")]
    executable = None
    if engine == "pi":
        packages = root / "bench/adapters/node_modules/@earendil-works"
        for package in ("pi-agent-core", "pi-ai"):
            path = packages / package / "package.json"
            if not path.exists():
                raise ValueError("install the pinned benchmark adapter dependencies first")
            version = json.loads(path.read_text())["version"]
            if version != PI_VERSION:
                raise ValueError("Pi installed version differs from benchmark pin")
            metadata[package] = version
        metadata["dependency_lock_sha256"] = file_hash(root / "bench/adapters/pnpm-lock.yaml")
    elif engine == 'fx':
        package = root / 'bench/adapters/node_modules/libfx'
        if not (package / 'package.json').exists():
            raise ValueError('install the pinned benchmark adapter dependencies first')
        version = json.loads((package / 'package.json').read_text())['version']
        if version != '0.0.16':
            raise ValueError('FX installed version differs from benchmark pin')
        arch = {'arm64': 'arm64', 'aarch64': 'arm64', 'x86_64': 'x64', 'AMD64': 'x64'}.get(platform.machine())
        system = {'Darwin': 'darwin', 'Linux': 'linux'}.get(platform.system())
        # Since 0.0.9 the addon ships in an optional per-platform package next
        # to libfx (glibc only on Linux), which libfx's own loader imports.
        flavour = {'darwin': '', 'linux': '-gnu'}.get(system, '')
        addon = package.resolve().parent / '@libfx' / f'libfx-{system}-{arch}{flavour}' / 'libfx.node'
        if not addon.exists():
            raise ValueError('FX pinned native addon unavailable on this platform')
        metadata.update(libfx_version=version, backend='native',
                        release_source_revision='4e42e5f610658efb64445f5dd31d795c721a21ce',
                        native_addon_sha256=file_hash(addon),
                        sdk_sources_sha256={p.name: file_hash(p) for p in sorted(package.glob('*.js'))},
                        dependency_lock_sha256=file_hash(root / 'bench/adapters/pnpm-lock.yaml'))
    elif engine == "codex":
        executable = shutil.which("codex")
        if not executable:
            raise ValueError("Codex is not installed")
        executable = Path(executable).resolve()
        if executable.suffix == ".js":
            # npm packaging: measure the native server directly, no npm launcher.
            # Nested (older npm) or flat (sibling platform package) layouts.
            candidates = list(executable.parent.parent.glob(
                "node_modules/@openai/codex-*/vendor/*/bin/codex")) or list(
                executable.parent.parent.parent.glob("codex-*/vendor/*/bin/codex"))
            if len(candidates) != 1:
                raise ValueError("cannot unambiguously locate the native Codex executable")
            executable = candidates[0]
        metadata["codex_sha256"] = file_hash(executable)
        metadata["codex_version"] = subprocess.check_output([str(executable), "--version"],
            env=clean_env(), text=True, stderr=subprocess.DEVNULL, timeout=5).strip()
    elif engine == "opencode":
        executable = opencode_executable(root)
        metadata.update(opencode_sha256=file_hash(executable), opencode_package=executable.parent.parent.name,
                        opencode_release_source_revision=OPENCODE_SOURCE_REVISION,
                        durability="sqlite_wal_synchronous_normal")
        # Private empty HOME: the version probe must not read personal configuration.
        with tempfile.TemporaryDirectory(dir=root / ".local") as home:
            metadata["opencode_version"] = subprocess.check_output(
                [str(executable), "--version"], env={**clean_env(), "HOME": home},
                cwd=home, text=True, stderr=subprocess.DEVNULL, timeout=10).strip()
        if metadata["opencode_version"] != OPENCODE_VERSION:
            raise ValueError("opencode native version differs from benchmark pin")
    elif engine == "claude-code":
        # Pinned npm install under .local; measure the platform package's native
        # executable directly, never the wrapper package's launcher.
        modules = root / ".local/claude-code/node_modules/@anthropic-ai"
        wrapper = modules / "claude-code/package.json"
        if not wrapper.exists():
            raise ValueError("install the pinned Claude Code package under .local/claude-code first")
        if json.loads(wrapper.read_text())["version"] != CLAUDE_CODE_VERSION:
            raise ValueError("Claude Code installed version differs from benchmark pin")
        candidates = [path / "claude" for path in modules.glob("claude-code-*")
                      if (path / "claude").is_file()
                      and json.loads((path / "package.json").read_text())["version"] == CLAUDE_CODE_VERSION]
        if len(candidates) != 1:
            raise ValueError("cannot unambiguously locate the native Claude Code executable")
        executable = candidates[0].resolve()
        metadata["claude_code_package"] = executable.parent.name
        metadata["claude_code_sha256"] = file_hash(executable)
        metadata["claude_code_lock_sha256"] = file_hash(root / ".local/claude-code/package-lock.json")
        metadata["claude_code_version"] = subprocess.check_output([str(executable), "--version"],
            env=clean_env(), text=True, stderr=subprocess.DEVNULL, timeout=10).strip()
        if not metadata["claude_code_version"].startswith(CLAUDE_CODE_VERSION + " "):
            raise ValueError("Claude Code executable version differs from benchmark pin")
    return command, metadata, str(executable) if executable else None


# npm @earendil-works/pi-durable 1.4.0: its SLSA provenance names tag v1.4.0 of
# github.com/earendil-works/pi at this commit (packages/durable).
PI_DURABLE_PACKAGES = {"@earendil-works/pi-durable": PI_VERSION, "@earendil-works/chord": PI_VERSION,
                       "pi-ai-durable": PI_VERSION}
PI_DURABLE_SOURCE_REVISION = "4a080252f06caf63a525d7873c5d94d3c23887e0"


def pi_durable_metadata(root):
    """Pinned Pi Durable lifecycle adapter: versions, lock, Node, adapter hash."""
    modules = root / "bench/adapters/node_modules"
    metadata = {}
    for package, version in PI_DURABLE_PACKAGES.items():
        path = modules / package / "package.json"
        if not path.exists():
            raise ValueError("install the pinned benchmark adapter dependencies first")
        if json.loads(path.read_text())["version"] != version:
            raise ValueError("Pi Durable installed version differs from benchmark pin")
        metadata[package.rsplit("/", 1)[-1]] = version
    node = shutil.which("node")
    if not node:
        raise ValueError("Node.js is required for the Pi Durable adapter")
    metadata.update(
        pi_durable_source_revision=PI_DURABLE_SOURCE_REVISION,
        dependency_lock_sha256=file_hash(root / "bench/adapters/pnpm-lock.yaml"),
        adapter_sha256=file_hash(root / "bench/adapters/pi-durable.mjs"),
        node_sha256=file_hash(Path(node).resolve()),
        node_version=subprocess.check_output([node, "--version"], env=clean_env(), text=True, timeout=5).strip(),
        node_sqlite_version=subprocess.check_output([node, "-p", "process.versions.sqlite"],
                                                    env=clean_env(), text=True, timeout=5).strip())
    return metadata


# Tag v1.19.5 at github.com/anomalyco/opencode (formerly sst/opencode).
OPENCODE_VERSION = "1.19.5"
OPENCODE_SOURCE_REVISION = "810c0eba1a7348036f8bdf61e6632d0c36c6876c"


def opencode_executable(root):
    """The pinned npm release's native binary, not its launcher."""
    modules = root / ".local/opencode/node_modules"
    launcher = modules / "opencode-ai/package.json"
    if not launcher.exists() or json.loads(launcher.read_text())["version"] != OPENCODE_VERSION:
        raise ValueError(f"install opencode-ai@{OPENCODE_VERSION} under .local/opencode first")
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x64", "AMD64": "x64"}.get(platform.machine())
    system = {"Darwin": "darwin", "Linux": "linux"}.get(platform.system())
    # The default (glibc, AVX2) build only; baseline and musl variants fail explicitly.
    package = modules / f"opencode-{system}-{arch}"
    executable = package / "bin/opencode"
    if (not (package / "package.json").exists() or not executable.exists()
            or json.loads((package / "package.json").read_text())["version"] != OPENCODE_VERSION):
        raise ValueError("pinned opencode native executable unavailable on this platform")
    return executable


def validate_responses_workload(config):
    # Responses includes full history on every turn and repeats final text in
    # terminal events. Bound that cost separately from the binary fixture.
    output = config["chunks"] * config["chunk_bytes"]
    per_turn = config["history_bytes"] + output + 256
    turns = config["turns"]
    if (output > 1024 * 1024 or per_turn * turns > 8 * 1024 * 1024
            or config["concurrency"] * per_turn * turns * (turns + 1) // 2 > 512 * 1024 * 1024):
        raise ValueError("Responses workload exceeds full-history bounds")
