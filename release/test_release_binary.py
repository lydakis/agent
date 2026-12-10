import hashlib
import io
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import release_binary


class ReleaseBinaryTests(unittest.TestCase):
    def test_fetch_uses_the_release_archive_for_the_host(self):
        folder = self.enterContext(tempfile.TemporaryDirectory())
        for system, machine, suffix in (("darwin", "arm64", "darwin-aarch64"),
                                        ("linux", "arm64", "linux-aarch64"),
                                        ("linux", "x86_64", "linux-x86_64")):
            with self.subTest(system=system, machine=machine):
                name = f"sonny-1.2.3-{suffix}"
                data = f"synthetic release daemon for {suffix}".encode()
                archive = io.BytesIO()
                with tarfile.open(fileobj=archive, mode="w:gz") as tar:
                    member = tarfile.TarInfo(f"{name}/libexec/agent")
                    member.size = len(data)
                    tar.addfile(member, io.BytesIO(data))
                bundle = archive.getvalue()
                url = f"{release_binary.REPOSITORY}/v1.2.3/{name}.tar.gz"
                assets = {url: bundle, url + ".sha256": hashlib.sha256(bundle).hexdigest().encode()}
                with (patch.object(release_binary.sys, "platform", system),
                      patch.object(release_binary.platform, "machine", return_value=machine),
                      patch.object(release_binary, "download", side_effect=assets.pop)):
                    path = release_binary.fetch("v1.2.3", folder)
                    self.assertEqual(path.read_bytes(), data)
                    self.assertEqual(path, Path(folder) / "v1.2.3" / suffix / "agent")
                    self.assertTrue(path.stat().st_mode & 0o100)
                    self.assertEqual(release_binary.fetch("v1.2.3", folder), path)
                    self.assertFalse(assets)
