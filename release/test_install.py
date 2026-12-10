"""The installer against a local release on Linux and macOS, with no package changes."""
import hashlib
import io
import os
from pathlib import Path
import platform
import subprocess
import sys
import tarfile
import tempfile
import unittest

INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"


@unittest.skipUnless(sys.platform in ("linux", "darwin"), "the installer is for Linux and macOS")
class InstallTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "linux", "requires GNU mv")
    def test_a_release_that_cannot_run_leaves_the_installed_one_and_a_reinstall_replaces_it(self):
        self.install("linux")

    def test_a_mac_gets_the_darwin_release_linked_by_the_macs_own_mv(self):
        self.install("darwin")

    def install(self, os_name):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            prefix = root / "prefix"
            tools = root / "tools"
            tools.mkdir()
            arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(platform.machine(), platform.machine())
            name = f"sonny-1.2.3-{os_name}-{arch}"
            archive = root / f"{name}.tar.gz"

            def bundle(label, status=0):
                with tarfile.open(archive, "w:gz") as tar:
                    for program in ("bin/sonny", "libexec/agent"):
                        data = f"#!/bin/sh\necho {label}\nexit {status}\n".encode()
                        info = tarfile.TarInfo(f"{name}/{program}")
                        info.size, info.mode = len(data), 0o755
                        tar.addfile(info, io.BytesIO(data))
                digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                Path(str(archive) + ".sha256").write_text(f"{digest}  {archive.name}\n")

            tools_made = [("curl", 'cp "$RELEASE/${4##*/}" "$3"\n'), ("gh", "exit 1\n")]
            # Fail only the rename that installs the staged bundle.
            mv = 'case "$1" in */.sonny-install.*/sonny-*) [ -f "$RELEASE/fail-rename" ] && exit 1;; esac\n'
            if os_name == "darwin" and sys.platform == "linux":
                tools_made.append(("uname", '[ "$1" = -s ] && echo Darwin || exec /bin/uname "$@"\n'))
                # Emulate the Mac's mv with GNU mv.
                mv += 'case "$1" in -T*) exit 64;; -hf) shift; exec /bin/mv -Tf "$@";; esac\n'
            tools_made.append(("mv", mv + 'exec /bin/mv "$@"\n'))
            for tool, script in tools_made:
                (tools / tool).write_text("#!/bin/sh\n" + script)
                (tools / tool).chmod(0o755)
            env = dict(os.environ, PREFIX=str(prefix), RELEASE=str(root),
                       PATH=f"{tools}:/usr/bin:/bin", SONNY_VERSION="1.2.3", SONNY_PACKAGES="0")

            def run():
                return subprocess.run(["sh", INSTALLER], env=env,
                                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

            def installed():
                return subprocess.check_output([prefix / "bin/sonny", "--version"], text=True).strip()

            bundle("old")
            fresh = run()
            self.assertEqual(fresh.returncode, 0, fresh.stdout)
            self.assertEqual(installed(), "old")
            bundle("broken", status=1)
            refused = run()
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("installed Sonny is kept", refused.stdout)
            self.assertEqual(installed(), "old")
            bundle("repaired")
            failure = root / "fail-rename"
            failure.touch()
            self.assertNotEqual(run().returncode, 0)
            self.assertEqual(installed(), "old")
            failure.unlink()
            again = run()
            self.assertEqual(again.returncode, 0, again.stdout)
            self.assertEqual(installed(), "repaired")
            agent = prefix / "opt" / name / "libexec/agent"
            self.assertEqual(subprocess.check_output([agent], text=True).strip(), "repaired")
            # Nothing staged is left behind.
            self.assertEqual(sorted(p.name for p in (prefix / "opt").iterdir()), sorted([name, "sonny"]))
            self.assertEqual(sorted(p.name for p in (prefix / "bin").iterdir()), ["sonny"])


if __name__ == "__main__":
    unittest.main()
