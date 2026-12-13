"""Run the verified overlay and release trial in order, with independent receipts."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time

PINS = {
    "adapter": ("33be18f514da2857d372f4fd3148b44c2d5ef739",
                "25baf86995c7a45a12b5c4ec990ca710c23fe1c9"),
    "harness": ("c93875d815755477b9beff36a933bc1b2fb826d8",
                "b6452cfde6270043de854baab6a88d0f84aa6a74"),
    "product": ("b9cbb09d035db8b7c8ebe0e8ef6c21456c3c0523",
                "d0638e84555a0417d8970643b67dddd439e15cb9"),
}
HERE = Path(__file__).resolve().parent
OUT = Path("evidence")
MANIFEST = OUT / "manifest.json"
ORDERED = OUT / "ordered.jsonl"
MEDIA = {f"{name}.{ext}" for name in ("draft", "second", "failure") for ext in ("png", "gif")}
ROOT = Path(os.environ["CARGO_HOME"]).parent
PYTHON = ROOT / "venv/bin/python"


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True,
                                   timeout=10, stderr=subprocess.DEVNULL).strip()


def verify():
    for path, (commit, tree) in {"repo": (os.environ["EVIDENCE_COMMIT"], None), **PINS}.items():
        assert not Path(path).is_symlink()
        assert git(path, "rev-parse", "HEAD") == commit
        assert not git(path, "status", "--porcelain", "--untracked-files=all")
        if tree:
            assert git(path, "rev-parse", "HEAD^{tree}") == tree


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def receipt(with_pty=False):
    allowed = MEDIA | {MANIFEST.name}
    if with_pty:
        allowed.add(ORDERED.name)
    assert not OUT.is_symlink() and {p.name for p in OUT.iterdir()} == allowed
    assert all(p.is_file() and not p.is_symlink() and p.stat().st_size for p in OUT.iterdir())
    data = json.loads(MANIFEST.read_bytes())
    assert data["outputs"] == {name: digest(OUT / name) for name in MEDIA}
    checksum = digest(MANIFEST)
    if with_pty:
        with ORDERED.open() as stream:
            header = json.loads(next(stream))
            assert header["kind"] == "provenance" and header["manifest_sha256"] == checksum
            assert next(stream).strip()
    return checksum


def phase(name, timeout):
    # Only the phase runner emits diagnostics; keep failures out of the artifact paths.
    process = subprocess.run([PYTHON, "-B", "-u", HERE / "held_switch.py",
                              "--phase", name, "--source", "product", "--harness", "harness",
                              "--adapter", "adapter", "--out", OUT], timeout=timeout,
                             stderr=subprocess.DEVNULL)
    if process.returncode:
        raise SystemExit(1)


def overlay():
    # Checkout, package setup and preflight share three minutes. Reserve
    # the remainder of the five-minute allowance for the two uploads.
    deadline = time.monotonic() + int(os.environ["STARTED"]) + 180 - time.time()
    for cmd in ([sys.executable, "-m", "venv", "--system-site-packages", ROOT / "venv"],
                [PYTHON, "-m", "pip", "install", "--no-cache-dir", "-r", "harness/bench/requirements.txt"]):
        subprocess.run(cmd, check=True, timeout=remaining(deadline),
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert not OUT.exists() and not OUT.is_symlink()
    print("verified inputs and environment", flush=True)
    phase("preflight", min(30, remaining(deadline)))
    remaining(deadline)
    assert not OUT.exists() and not OUT.is_symlink()
    phase("overlay", 900)
    verify()
    (ROOT / "visual.sha256").write_text(receipt())
    print("validated six visuals and manifest")


def remaining(deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        raise TimeoutError
    return left


def pty():
    # No overlay object files in this build. The single shared deadline
    # covers both locked release builds, not thirty minutes per binary.
    manifest = (ROOT / "visual.sha256").read_text()
    assert receipt() == manifest
    print("verified clean product and overlay receipt", flush=True)
    deadline = time.monotonic() + 1800
    for target in (["--bin", "agent"], ["-p", "sonny", "--bin", "sonny"]):
        subprocess.run(["cargo", "build", "--locked", "--release", *target],
                       cwd="product", check=True, timeout=remaining(deadline),
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        print("built release", target[-1], flush=True)
    remaining(deadline)
    verify()
    phase("pty", 600)
    verify()
    assert receipt(with_pty=True) == manifest
    print("validated linked PTY receipt")


if __name__ == "__main__":
    stage = "inputs"
    try:
        if not __debug__ or os.environ["GITHUB_JOB"] != "held" or os.environ["GITHUB_RUN_ATTEMPT"] != "1":
            raise ValueError
        os.umask(0o077)
        (which,) = sys.argv[1:]
        assert which in ("overlay", "pty")
        target = ROOT / f"{which}-target"
        assert Path(os.environ["CARGO_TARGET_DIR"]) == target
        assert not target.exists() and not target.is_symlink()
        verify()
        stage = which
        (overlay if stage == "overlay" else pty)()
    except Exception as error:
        if isinstance(error, (TimeoutError, subprocess.TimeoutExpired)):
            reason = "budget"
        elif isinstance(error, subprocess.CalledProcessError):
            reason = "command"
        else:
            reason = "receipt_or_inputs"
        print(json.dumps({"failed": stage, "reason": reason}))
        raise SystemExit(1)
