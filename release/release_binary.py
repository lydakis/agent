#!/usr/bin/env python3
"""Fetch a published release's daemon, checked against its checksum.

    release_binary.py TAG [TAG ...] --into DIR

writes DIR/TAG/OS-ARCH/agent for each tag: the `agent` from that release's
build of Sonny for this machine's OS and architecture, after its tarball
matches the `.sha256` published beside it. Prints each path.
"""

import hashlib
import io
import platform
import re
import shutil
import stat
import sys
import tarfile
import tempfile
import time
import urllib.request
from pathlib import Path

REPOSITORY = "https://github.com/lydakis/agent/releases/download"
ARCHITECTURES = {"x86_64": "x86_64", "amd64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}


def download(url, attempts=4):
    for attempt in range(attempts):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                return response.read()
        except OSError as error:
            if attempt == attempts - 1:
                raise SystemExit(f"could not download {url}: {error}")
            time.sleep(2 ** attempt * 5)


def fetch(tag, into):
    """The path of `tag`'s daemon under `into`, downloaded once."""
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        raise SystemExit(f"expected a release tag such as v0.10.2, not {tag!r}")
    machine = ARCHITECTURES.get(platform.machine().lower())
    if sys.platform not in ("linux", "darwin") or machine is None:
        raise SystemExit("releases publish Linux and macOS x86_64 and aarch64 builds; pass --binary")
    host = f"{sys.platform}-{machine}"
    target = Path(into) / tag / host / "agent"
    if target.is_file():
        return target
    name = f"sonny-{tag[1:]}-{host}"
    tarball = download(f"{REPOSITORY}/{tag}/{name}.tar.gz")
    expected = download(f"{REPOSITORY}/{tag}/{name}.tar.gz.sha256").split()[0].decode()
    if hashlib.sha256(tarball).hexdigest() != expected:
        raise SystemExit(f"{name}.tar.gz does not match its published checksum")
    target.parent.mkdir(parents=True, exist_ok=True)
    # Publish only a complete executable: other callers may reuse it at once.
    with tempfile.TemporaryDirectory(dir=target.parent) as stage:
        ready = Path(stage) / "agent"
        with tarfile.open(fileobj=io.BytesIO(tarball)) as archive:
            member = archive.getmember(f"{name}/libexec/agent")
            with archive.extractfile(member) as source, ready.open("wb") as output:
                shutil.copyfileobj(source, output)
        ready.chmod(ready.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        ready.replace(target)
    return target


def main(argv):
    if "--into" not in argv or argv.index("--into") != len(argv) - 2 or len(argv) < 3:
        raise SystemExit(__doc__)
    into = argv[-1]
    for tag in argv[:-2]:
        print(fetch(tag, into))


if __name__ == "__main__":
    main(sys.argv[1:])
